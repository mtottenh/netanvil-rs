#!/usr/bin/env bash
#
# Generate mTLS certificates for netanvil-rs leader/agent communication.
#
# Creates:
#   certs/ca.crt, certs/ca.key         - Certificate Authority
#   certs/leader.crt, certs/leader.key - Leader client certificate
#   certs/agent.crt, certs/agent.key   - Agent server certificate
#
# Usage:
#   ./scripts/gen-certs.sh [DIRECTORY [NAME_OR_ADDRESS_OF_AN_AGENT...]]
#
# The leader checks that an agent has a certificate for the address by which it
# reaches the agent, so list all of those, for example:
#   ./scripts/gen-certs.sh certs agent1.example.com 10.0.0.2
# localhost is always included.
#
# Then:
#   netanvil-cli agent --listen 9090 --tls-ca certs/ca.crt --tls-cert certs/agent.crt --tls-key certs/agent.key --trusted-san leader
#   netanvil-cli leader --workers localhost:9090 --tls-ca certs/ca.crt --tls-cert certs/leader.crt --tls-key certs/leader.key ...
#
# Each machine needs ca.crt and its own certificate and key. Keep ca.key to
# yourself: it can make a leader of anybody.

set -euo pipefail

OUTDIR="${1:-certs}"
shift || true
DAYS=3650  # 10 years for dev certs

AGENT_NAMES="DNS:localhost,IP:127.0.0.1"
byte='(25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])'
label='[A-Za-z0-9_]([A-Za-z0-9_-]*[A-Za-z0-9_])?'
for name in "$@"; do
    if [[ $name =~ ^($byte\.){3}$byte$ || $name =~ ^[0-9A-Fa-f:.]*:[0-9A-Fa-f:.]*$ ]]; then
        AGENT_NAMES+=",IP:$name"
    elif [[ $name =~ ^(\*\.)?($label\.)*$label$ && $name =~ [^0-9.] ]]; then
        AGENT_NAMES+=",DNS:$name"
    else
        echo "$0: '$name' is neither a host name nor an IP address (without a port)" >&2
        exit 1
    fi
done

# openssl reports progress as well, which is only of interest if it fails.
quietly() {
    local said
    if ! said=$("$@" 2>&1); then
        echo "$0: this command failed: $*" >&2
        echo "$said" >&2
        exit 1
    fi
}

# Sign a request with the CA. Some clients insist on the key identifiers.
sign() {
    local name=$1 names=$2 usage=$3
    printf '%s\n' "subjectAltName=$names" "extendedKeyUsage=$usage" \
        "keyUsage=critical,digitalSignature" "basicConstraints=critical,CA:FALSE" \
        "subjectKeyIdentifier=hash" "authorityKeyIdentifier=keyid" > "$OUTDIR/$name.ext"
    quietly openssl x509 -req -in "$OUTDIR/$name.csr" \
        -CA "$OUTDIR/ca.crt" -CAkey "$OUTDIR/ca.key" -CAcreateserial \
        -days "$DAYS" -out "$OUTDIR/$name.crt" -extfile "$OUTDIR/$name.ext"
}

# Keys are only for their owner. Files that are written over would keep their
# permissions.
umask 077
mkdir -p "$OUTDIR"
rm -f "$OUTDIR"/{ca,leader,agent}.{key,crt}

echo "==> Generating CA..."
quietly openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
    -days "$DAYS" -nodes \
    -keyout "$OUTDIR/ca.key" -out "$OUTDIR/ca.crt" \
    -subj "/CN=netanvil-rs CA" \
    -addext "keyUsage=critical,keyCertSign,cRLSign"

# Only for servers: an agent cannot use it to control another one.
echo "==> Generating agent certificate..."
quietly openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
    -nodes -keyout "$OUTDIR/agent.key" -out "$OUTDIR/agent.csr" \
    -subj "/CN=netanvil-rs agent"
sign agent "$AGENT_NAMES" serverAuth

echo "==> Generating leader certificate..."
quietly openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
    -nodes -keyout "$OUTDIR/leader.key" -out "$OUTDIR/leader.csr" \
    -subj "/CN=netanvil-rs leader"
sign leader DNS:leader clientAuth

rm -f "$OUTDIR"/{leader,agent}.{csr,ext} "$OUTDIR/ca.srl"

echo ""
echo "Certificates generated in $OUTDIR/:"
ls -la "$OUTDIR/"
echo ""
echo "Agent:"
echo "  netanvil-cli agent --listen 9090 \\"
echo "    --tls-ca $OUTDIR/ca.crt --tls-cert $OUTDIR/agent.crt --tls-key $OUTDIR/agent.key \\"
echo "    --trusted-san leader"
echo ""
echo "Leader:"
echo "  netanvil-cli leader --workers localhost:9090 --url http://example.com --rps 100 --duration 10s \\"
echo "    --tls-ca $OUTDIR/ca.crt --tls-cert $OUTDIR/leader.crt --tls-key $OUTDIR/leader.key"
