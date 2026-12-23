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
for name in "$@"; do
    case "$name" in
        *:*) AGENT_NAMES+=",IP:$name" ;;
        *[!0-9.]*) AGENT_NAMES+=",DNS:$name" ;;
        *) AGENT_NAMES+=",IP:$name" ;;
    esac
done

# Keys are only for their owner.
umask 077
mkdir -p "$OUTDIR"

echo "==> Generating CA..."
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
    -days "$DAYS" -nodes \
    -keyout "$OUTDIR/ca.key" -out "$OUTDIR/ca.crt" \
    -subj "/CN=netanvil-rs CA" \
    2>/dev/null

# Only for servers: an agent cannot use it to control another one.
echo "==> Generating agent certificate..."
openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
    -nodes -keyout "$OUTDIR/agent.key" -out "$OUTDIR/agent.csr" \
    -subj "/CN=netanvil-rs agent" \
    2>/dev/null

openssl x509 -req -in "$OUTDIR/agent.csr" \
    -CA "$OUTDIR/ca.crt" -CAkey "$OUTDIR/ca.key" -CAcreateserial \
    -days "$DAYS" -out "$OUTDIR/agent.crt" \
    -extfile <(printf "subjectAltName=%s\nextendedKeyUsage=serverAuth\n" "$AGENT_NAMES") \
    2>/dev/null

echo "==> Generating leader certificate..."
openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
    -nodes -keyout "$OUTDIR/leader.key" -out "$OUTDIR/leader.csr" \
    -subj "/CN=netanvil-rs leader" \
    2>/dev/null

openssl x509 -req -in "$OUTDIR/leader.csr" \
    -CA "$OUTDIR/ca.crt" -CAkey "$OUTDIR/ca.key" -CAcreateserial \
    -days "$DAYS" -out "$OUTDIR/leader.crt" \
    -extfile <(printf "subjectAltName=DNS:leader\nextendedKeyUsage=clientAuth\n") \
    2>/dev/null

# Clean up CSRs
rm -f "$OUTDIR"/*.csr "$OUTDIR"/*.srl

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
