#!/bin/bash
# One run of the prototype against the server in crates/netanvil-cli/examples/session_server.rs,
# both on this machine.
#
# usage: prototype/run.sh <visit> <requests per second> <pause in s> <duration in s> [options of `test`]
#
# The visit is one of
#   design  the visit of section 4 of the design in Lua: 4.6 requests on average, the pause is the
#           median before a page
#   simple  7 requests in Lua, without forms and JSON; the pause is the mean
#   rust    the same 7 requests without Lua
#   today   single requests from a Lua script that looks at each response; no sessions, no pauses
#   plain   single requests without a script; no sessions, no pauses
# The duration contains the warm-up. Delays count after it, so it should be as long as a visit.
#
# Variables, with their defaults:
#   WORKERS=1  TOOL_CPUS=0,1  SERVER_CPUS=2,3
#   DELAY=5           the server answers after so many ms
#   STALL="0 0"       from this second on, it does not answer for so many seconds
#   TARGETS=1         spread the sessions over so many addresses, from 127.0.0.1 to 127.0.0.8
#   ADDRESS=          use this address of the machine instead. For loopback addresses the kernel
#                     uses resting ports again after 1 s, for all others after 60 s
#   OWN=              1: each session opens a connection and closes it when it leaves
#   OWN_PORTS=        bind: the tool picks the local ports, not the kernel
#   TLS=              1: with TLS, X25519 first, and a full handshake for each connection
#   DEFAULT_MALLOC=   1: leave the "fast bins" of glibc on
#   NAME=             where to keep the output: target/prototype/<name>
set -euo pipefail
cd "$(dirname "$0")/.."
[ $# -ge 4 ] || { sed -n '2,/^set/{/^set/d;s/^# \{0,1\}//;p}' "$0"; exit 2; }
visit=$1 rate=$2 pause=$3 duration=$4
shift 4

case $visit in
  design) sessions=$((rate * 10 / 46)) ;;
  simple | rust) sessions=$((rate / 7)) ;;
  today | plain) sessions=$rate; set -- --scheduler poisson "$@" ;; # later steps come at random times, too
  *) echo "no visit is called $visit" >&2; exit 2 ;;
esac
out=target/prototype/${NAME:-$visit-$rate}
mkdir -p "$out"

scheme=http
if [ -n "${TLS:-}" ]; then
  scheme=https
  export TLS=$out/ca.pem X25519_FIRST=1
  set -- --target-ca "$out/ca.pem" --target-no-resumption "$@"
else
  unset TLS
fi
bases=()
if [ -n "${ADDRESS:-}" ]; then
  bases=("$scheme://$ADDRESS:9100")
else
  for i in $(seq "${TARGETS:-1}"); do bases+=("$scheme://127.0.0.$i:9100"); done
fi

script() { # name in visits/
  local list
  list=$(printf '"%s", ' "${bases[@]}")
  sed "s|BASES|{ ${list%, } }|; s|PAUSE|$pause|" "prototype/visits/$1.lua" > "$out/visit.lua"
  set_url "${bases[0]}/"
  url+=(--plugin "$out/visit.lua" --plugin-memory 1024)
}
set_url() { url=(); for u in "$@"; do url+=(--url "$u"); done; }
case $visit in
  plain) set_url "${bases[0]}/products" ;;
  today) script today ;;
  rust) set_url "${bases[@]}"; export NATIVE_SESSIONS=$pause ;;
  *) script "$visit" ;;
esac

# As if the script had said what it reads: one header, and the body only for the visit with JSON.
case $visit in
  design) export CAPTURE_LITTLE=1 CAPTURE_BODY=1 ;;
  simple | rust) export CAPTURE_LITTLE=1 ;;
esac
export SESSION_STATES=${SESSION_STATES:-100} # Lua states for each worker
export URLS=one                              # one parsed URL makes room, not all of them
[ -z "${OWN:-}" ] || export OWN_CONNECTIONS=1
[ -n "${DEFAULT_MALLOC:-}" ] || export GLIBC_TUNABLES=glibc.malloc.mxfast=0
ulimit -n "$(ulimit -Hn)"

# The server prints what it saw when its input ends.
coproc server { exec target/release/examples/session_server 9100 "${SERVER_CPUS:-2,3}" "${DELAY:-5}" ${STALL:-0 0} 2>&1; }
server_out=${server[0]} server_in=${server[1]}
sleep 0.5
PRINT_DELAYS=1 taskset -c "${TOOL_CPUS:-0,1}" target/release/netanvil-cli test "${url[@]}" \
  --cores "${WORKERS:-1}" --rps "$sessions" --duration "${duration}s" "$@" \
  > "$out/tool.txt" 2> "$out/workers.txt" &
tool=$!
memory=0
while kill -0 $tool 2>/dev/null; do
  memory=$(awk '/VmHWM/ {print int($2 / 1024)}' /proc/$tool/status 2>/dev/null || true)
  [ -z "$memory" ] || most=$memory
  sleep 0.5
done
code=0
wait $tool || code=$?
exec {server_in}>&-
cat <&"$server_out" > "$out/server.txt" || true

echo "$visit, $rate requests per second asked for: exit code $code, ${most:-0} MiB, output in $out"
grep -E "Request rate|Delayed \(>1ms\)|Total errors" "$out/tool.txt" || true
grep -E "sessions started|duration p50|resumed|delay of|^ports:" "$out/workers.txt" | cut -c1-230 || true
cat "$out/server.txt"
