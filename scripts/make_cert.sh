#!/usr/bin/env bash
# Creates a stable local self-signed code-signing certificate in the user's login keychain.
# macOS TCC (System Audio Recording) keys permissions to the signing identity; ad-hoc
# signatures change hash on every rebuild and cause taps to silently stream zeroes.
set -euo pipefail

CERT_NAME="${MEOWSOUND_CERT_NAME:-MeowSound Local Dev}"

if security find-identity -v -p codesigning | grep -Fq "\"${CERT_NAME}\""; then
  echo "Trusted certificate '${CERT_NAME}' already exists in keychain."
  exit 0
fi

if security find-identity -p codesigning | grep -Fq "\"${CERT_NAME}\""; then
  echo "Certificate '${CERT_NAME}' is already in login keychain, but NOT YET TRUSTED for Code Signing."
  echo "Action required: open Keychain Access -> login -> '${CERT_NAME}' -> Trust -> Code Signing: Always Trust."
  exit 0
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "${TMP_DIR}"' EXIT

P12_PASS="$(openssl rand -hex 16)"
export P12_PASS

cat > "${TMP_DIR}/cert.cfg" <<EOF
[ req ]
default_bits       = 2048
distinguished_name = req_dn
prompt             = no
x509_extensions    = codesign_ext

[ req_dn ]
CN = ${CERT_NAME}
O  = MeowSound Local

[ codesign_ext ]
keyUsage         = critical, digitalSignature
extendedKeyUsage = critical, codeSigning
basicConstraints = critical, CA:false
EOF

# macOS `security import` rejects OpenSSL 3/4 default PBES2/AES-256-CBC PKCS#12 files.
# Prefer macOS's built-in LibreSSL (`/usr/bin/openssl`), falling back to `openssl` with `-legacy`.
if [[ -x "/usr/bin/openssl" ]]; then
  /usr/bin/openssl req -x509 -newkey rsa:2048 -nodes \
    -keyout "${TMP_DIR}/key.pem" \
    -out "${TMP_DIR}/cert.pem" \
    -days 3650 \
    -config "${TMP_DIR}/cert.cfg"

  /usr/bin/openssl pkcs12 -export \
    -out "${TMP_DIR}/cert.p12" \
    -inkey "${TMP_DIR}/key.pem" \
    -in "${TMP_DIR}/cert.pem" \
    -passout env:P12_PASS
else
  openssl req -x509 -newkey rsa:2048 -nodes \
    -keyout "${TMP_DIR}/key.pem" \
    -out "${TMP_DIR}/cert.pem" \
    -days 3650 \
    -config "${TMP_DIR}/cert.cfg"

  openssl pkcs12 -legacy -export \
    -out "${TMP_DIR}/cert.p12" \
    -inkey "${TMP_DIR}/key.pem" \
    -in "${TMP_DIR}/cert.pem" \
    -passout env:P12_PASS
fi

security import "${TMP_DIR}/cert.p12" \
  -k "${HOME}/Library/Keychains/login.keychain-db" \
  -P "${P12_PASS}" \
  -x

echo "Created '${CERT_NAME}' in login keychain."
echo "Next step: open Keychain Access -> login -> '${CERT_NAME}' -> Trust -> Code Signing: Always Trust."
echo "When codesign later asks to use the '${CERT_NAME}' key, click \"Allow\" (not \"Always Allow\")."
