#!/usr/bin/env bash
#
# Certificates as scripts/gen-certs.sh of release 0.1.36 made them, in the directory
# $1. They do not say what they are for.

set -euo pipefail

mkdir -p "$1"
cd "$1"
new=(openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes)
signed=(openssl x509 -req -CA ca.crt -CAkey ca.key -CAcreateserial -days 3650)

"${new[@]}" -x509 -days 3650 -keyout ca.key -out ca.crt -subj "/CN=netanvil-rs CA"

"${new[@]}" -keyout agent.key -out agent.csr -subj "/CN=netanvil-rs agent"
"${signed[@]}" -in agent.csr -out agent.crt \
    -extfile <(printf "subjectAltName=DNS:localhost,IP:127.0.0.1")

"${new[@]}" -keyout leader.key -out leader.csr -subj "/CN=netanvil-rs leader"
"${signed[@]}" -in leader.csr -out leader.crt

rm -f ./*.csr ./*.srl
