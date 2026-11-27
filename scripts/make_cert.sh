#!/usr/bin/env bash
# Creates a stable local self-signed code-signing certificate in the user's login keychain.
# macOS TCC (System Audio Recording) keys permissions to the signing identity; ad-hoc
# signatures change hash on every rebuild and cause taps to silently stream zeroes.
set -euo pipefail

CERT_NAME="${SOUNDMIX_CERT_NAME:-SoundMix Local Dev}"

if security find-identity -p codesigning | grep -Fq "\"${CERT_NAME}\""; then
  echo "Certificate '${CERT_NAME}' already exists in keychain."
  exit 0
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT

cat > "${TMP_DIR}/cert.cfg" <<EOF
[ req ]
default_bits       = 2048
distinguished_name = req_dn
prompt             = no
x509_extensions    = codesign_ext

[ req_dn ]
CN = ${CERT_NAME}
O  = SoundMix Local

[ codesign_ext ]
keyUsage         = critical, digitalSignature
extendedKeyUsage = critical, codeSigning
basicConstraints = critical, CA:false
EOF

openssl req -x509 -newkey rsa:2048 -nodes \
  -keyout "${TMP_DIR}/key.pem" \
  -out "${TMP_DIR}/cert.pem" \
  -days 3650 \
  -config "${TMP_DIR}/cert.cfg" 2>/dev/null

openssl pkcs12 -export \
  -out "${TMP_DIR}/cert.p12" \
  -inkey "${TMP_DIR}/key.pem" \
  -in "${TMP_DIR}/cert.pem" \
  -passout pass:soundmix-local

security import "${TMP_DIR}/cert.p12" \
  -k "${HOME}/Library/Keychains/login.keychain-db" \
  -P "soundmix-local" \
  -T /usr/bin/codesign

echo "Created '${CERT_NAME}' in login keychain."
echo "Note: if codesign warns it is untrusted, open Keychain Access -> login -> '${CERT_NAME}' -> Trust -> Code Signing: Always Trust."
