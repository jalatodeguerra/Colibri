#!/bin/bash
# Regenerates the test-only certificates in this folder (needs OpenSSL 3). They exist so that the
# TLS tests need no extra dependency and no network; nothing here protects anything.
#
#   ca.pem             root the tests trust (self-signed for 100 years from the day it is made;
#                      rustls does not look at the dates of a root, only at those of the chain)
#   server.pem/-key    leaf of ca: `localhost`, `colibri.test`, 127.0.0.1 and ::1
#   server2.pem/-key   a second leaf of ca for the same names (the reload tests tell them apart)
#   other-name.pem/-key  leaf of ca for `other.example` only (a name mismatch)
#   expired.pem/-key   leaf of ca that expired on 2020-01-02
#   chain.pem/-key     leaf of an intermediate of ca, followed by the intermediate (a chain)
#   rsa.pem/-key       leaf of ca with an RSA key in the traditional `RSA PRIVATE KEY` form
#   rogue-ca.pem       a second root, which the tests do not trust
#
# The keys of the two roots and of the intermediate are thrown away (a temporary folder), so
# no one can issue another certificate under them; the leaves are for `localhost`,
# `colibri.test` (a reserved name), `other.example` and the loopback addresses only.
#   rogue.pem/-key     leaf of rogue-ca for the names of server.pem
set -euo pipefail
cd "$(dirname "$0")"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
start=20200101000000Z
end=21200101000000Z

cat > "$work/ca.cnf" <<CNF
[ca]
default_ca = CA_default
[CA_default]
database = $work/index.txt
new_certs_dir = $work
serial = $work/serial
default_md = sha256
policy = policy_any
unique_subject = no
copy_extensions = none
[policy_any]
commonName = supplied
[v3_ca]
basicConstraints = critical, CA:TRUE
keyUsage = critical, keyCertSign, cRLSign
subjectKeyIdentifier = hash
[v3_leaf]
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature
extendedKeyUsage = serverAuth
subjectAltName = DNS:localhost, DNS:colibri.test, IP:127.0.0.1, IP:::1
[v3_other]
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature
extendedKeyUsage = serverAuth
subjectAltName = DNS:other.example
CNF

: > "$work/index.txt"
echo 01 > "$work/serial"

ec() { openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$1"; }

# issue <issuer-cert> <issuer-key> <ext-section> <subject-cn> <key> <out-cert> [start end]
issue() {
  local icert=$1 ikey=$2 ext=$3 cn=$4 key=$5 out=$6 s=${7:-$start} e=${8:-$end}
  openssl req -new -key "$key" -subj "/CN=$cn" -out "$work/req.csr"
  openssl ca -batch -config "$work/ca.cnf" -cert "$icert" -keyfile "$ikey" -extensions "$ext" \
    -startdate "$s" -enddate "$e" -in "$work/req.csr" -out "$work/issued.pem" -notext 2>/dev/null
  openssl x509 -in "$work/issued.pem" -out "$out"
}

selfsign() {
  openssl req -x509 -new -key "$2" -subj "/CN=$1" -out "$3" -days 36500 \
    -addext "basicConstraints=critical,CA:TRUE" -addext "keyUsage=critical,keyCertSign,cRLSign"
}

ec "$work/ca.key"; selfsign "Colibri test CA" "$work/ca.key" ca.pem
ec "$work/rogue.key"; selfsign "Colibri rogue CA" "$work/rogue.key" rogue-ca.pem

ec server-key.pem;     issue ca.pem "$work/ca.key" v3_leaf  "Colibri test server"   server-key.pem     server.pem
ec server2-key.pem;    issue ca.pem "$work/ca.key" v3_leaf  "Colibri test server 2" server2-key.pem    server2.pem
ec other-name-key.pem; issue ca.pem "$work/ca.key" v3_other "Colibri other name"    other-name-key.pem other-name.pem
ec expired-key.pem;    issue ca.pem "$work/ca.key" v3_leaf  "Colibri expired"       expired-key.pem    expired.pem 20200101000000Z 20200102000000Z
ec "$work/int.key"
issue ca.pem "$work/ca.key" v3_ca "Colibri test intermediate" "$work/int.key" "$work/int.pem"
ec chain-key.pem
issue "$work/int.pem" "$work/int.key" v3_leaf "Colibri chain leaf" chain-key.pem "$work/chain-leaf.pem"
cat "$work/chain-leaf.pem" "$work/int.pem" > chain.pem
openssl genrsa -traditional -out rsa-key.pem 2048 2>/dev/null
issue ca.pem "$work/ca.key" v3_leaf "Colibri RSA server" rsa-key.pem rsa.pem
ec rogue-key.pem
: > "$work/index.txt"
issue rogue-ca.pem "$work/rogue.key" v3_leaf "Colibri rogue server" rogue-key.pem rogue.pem
