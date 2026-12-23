#!/usr/bin/env bash
#
# Generate mTLS certificates for netanvil-rs leader/agent communication.
#
# Usage:
#   ./scripts/gen-certs.sh [--new-ca] [DIRECTORY [NAME_OR_ADDRESS_OF_AN_AGENT...]]
#
# Each run makes a certificate for one agent. The leader checks that it is for the
# address by which it reaches the agent, so list all of those, for example:
#   ./scripts/gen-certs.sh certs agent1.example.com 10.0.0.2
# localhost is always included. The files are named after the first name:
#   certs/agent-agent1.example.com.crt, certs/agent-agent1.example.com.key
#
# The first run also creates these, which later runs use again:
#   certs/ca.crt, certs/ca.key         - Certificate authority (CA)
#   certs/leader.crt, certs/leader.key - Leader client certificate
# So to add an agent, run it again with the names of that agent. For a new leader
# certificate, move the old one away first.
#
# With --new-ca, everything is made anew. Then no node accepts another one until
# all of them have new files.
#
# Files that are replaced are copied to certs/old-DATE-TIME before.
#
# Each machine needs ca.crt and its own certificate and key. Keep ca.key to
# yourself: it can make a leader of anybody.

set -euo pipefail

fail() {
    echo "$0: $*" >&2
    exit 1
}

NEW_CA=
if [[ ${1-} == --new-ca ]]; then
    NEW_CA=yes
    shift
fi
[[ ${1-} != -* ]] || fail "unknown option $1"
OUTDIR="${1:-certs}"
shift || true
DAYS=3650  # 10 years for dev certs

AGENT="agent-${1:-localhost}"
AGENT="${AGENT//:/_}"
AGENT="${AGENT//\*/any}"

AGENT_NAMES="DNS:localhost,IP:127.0.0.1"
byte='(25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])'
label='[A-Za-z0-9_]([A-Za-z0-9_-]*[A-Za-z0-9_])?'
for name in "$@"; do
    if [[ $name =~ ^($byte\.){3}$byte$ || $name =~ ^[0-9A-Fa-f:.]*:[0-9A-Fa-f:.]*$ ]]; then
        AGENT_NAMES+=",IP:$name"
    elif [[ $name =~ ^(\*\.)?($label\.)*$label$ && $name =~ [^0-9.] ]]; then
        AGENT_NAMES+=",DNS:$name"
    else
        fail "'$name' is neither a host name nor an IP address (without a port)"
    fi
done

# Whether there are a certificate and its key. One alone is of no use, but it may
# be all that is left of something important.
have() {
    local crt="$OUTDIR/$1.crt" key="$OUTDIR/$1.key"
    [[ -e $crt || -e $key ]] || return 1
    [[ -e $crt ]] || fail "there is $key, but not $crt. Restore it, or move the key away"
    [[ -e $key ]] || fail "there is $crt, but not $key. Restore it, or move the certificate away"
}

# Keys are only for their owner.
umask 077
mkdir -p "$OUTDIR"

# Everything is made here and only moved once it is complete.
NEW=$(mktemp -d "$OUTDIR/.new-XXXXXX")
trap 'rm -rf "$NEW"' EXIT

# openssl reports progress as well, which is only of interest if it fails.
quietly() {
    local said
    if ! said=$("$@" 2>&1); then
        echo "$0: this command failed, nothing was changed: $*" >&2
        echo "$said" >&2
        exit 1
    fi
}

# Create a key and a certificate from the CA. Some clients insist on the key
# identifiers.
issue() {
    local name=$1 subject=$2 names=$3 usage=$4
    quietly openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
        -nodes -keyout "$NEW/$name.key" -out "$NEW/request" -subj "/CN=$subject"
    printf '%s\n' "subjectAltName=$names" "extendedKeyUsage=$usage" \
        "keyUsage=critical,digitalSignature" "basicConstraints=critical,CA:FALSE" \
        "subjectKeyIdentifier=hash" "authorityKeyIdentifier=keyid" > "$NEW/extensions"
    quietly openssl x509 -req -in "$NEW/request" -CA "$CA/ca.crt" -CAkey "$CA/ca.key" \
        -set_serial "0x$(openssl rand -hex 16)" \
        -days "$DAYS" -out "$NEW/$name.crt" -extfile "$NEW/extensions"
    rm "$NEW/request" "$NEW/extensions"
}

# Also those of releases that had one certificate for all agents.
shopt -s nullglob
existing=("$OUTDIR"/{ca,leader,agent}.{crt,key} "$OUTDIR"/agent-*.{crt,key})
for i in "${!existing[@]}"; do
    [[ -e ${existing[$i]} ]] || unset "existing[$i]"
done

CA="$OUTDIR"
if [[ -z $NEW_CA ]] && have ca; then
    echo "==> Using the CA in $OUTDIR"
elif [[ -z $NEW_CA ]] && (( ${#existing[@]} )); then
    fail "there are certificates in $OUTDIR, but not their CA. Restore ca.crt and ca.key, or use" \
        "--new-ca, after which every node needs new files"
else
    echo "==> Generating CA..."
    CA="$NEW"
    quietly openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
        -days "$DAYS" -nodes -keyout "$NEW/ca.key" -out "$NEW/ca.crt" \
        -subj "/CN=netanvil-rs CA" -addext "keyUsage=critical,keyCertSign,cRLSign"
fi

# Only for servers: an agent cannot use it to control another one.
echo "==> Generating agent certificate..."
issue "$AGENT" "netanvil-rs agent" "$AGENT_NAMES" serverAuth

if [[ $CA == "$NEW" ]] || ! have leader; then
    echo "==> Generating leader certificate..."
    issue leader "netanvil-rs leader" DNS:leader clientAuth
fi

# What will be replaced, and what is of no use with another CA.
old=() useless=()
for file in "${existing[@]}"; do
    if [[ -e $NEW/${file##*/} ]]; then
        old+=("$file")
    elif [[ $CA == "$NEW" ]]; then
        useless+=("$file")
    fi
done
if (( ${#old[@]} + ${#useless[@]} )); then
    backup=$(mktemp -d "$OUTDIR/old-$(date +%Y%m%d-%H%M%S)-XXXX")
    cp -p "${old[@]}" "${useless[@]}" "$backup/"
    chmod 600 "$backup"/*
    echo "==> The previous files are in $backup"
fi
mv -f "$NEW"/* "$OUTDIR/"
if (( ${#useless[@]} )); then
    rm -f "${useless[@]}"
fi
# Keys from before may have other permissions.
chmod 600 "$OUTDIR"/{ca,leader,"$AGENT"}.key

echo ""
echo "Files in $OUTDIR/ for each machine:"
echo "  agent (${*:-localhost}): ca.crt $AGENT.crt $AGENT.key"
echo "  leader: ca.crt leader.crt leader.key"
echo "Keep ca.key to yourself. It is needed to add agents."
if [[ -n $NEW_CA ]]; then
    echo ""
    echo "The CA is new: EVERY node needs new files, and no node with the previous ones is"
    echo "accepted by one with these. Run this again for each other agent."
fi
echo ""
echo "Agent:"
echo "  netanvil-cli agent --listen 9090 \\"
echo "    --tls-ca $OUTDIR/ca.crt --tls-cert $OUTDIR/$AGENT.crt --tls-key $OUTDIR/$AGENT.key \\"
echo "    --trusted-san leader"
echo ""
echo "Leader:"
echo "  netanvil-cli leader --workers ${1:-localhost}:9090 --url http://example.com --rps 100 --duration 10s \\"
echo "    --tls-ca $OUTDIR/ca.crt --tls-cert $OUTDIR/leader.crt --tls-key $OUTDIR/leader.key"
