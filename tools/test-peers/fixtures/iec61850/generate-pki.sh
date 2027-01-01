#!/bin/sh
# One throwaway CA per isolated interop environment. Never reuse a previous identity.
set -eu
umask 077
if [ "$#" -ne 1 ]; then
    echo "usage: $0 NEW_PRIVATE_DIRECTORY" >&2
    exit 2
fi
# macOS ships LibreSSL, which rejects the OPC UA application URI in the SAN.
if ! openssl version | grep -q '^OpenSSL 3\.'; then
    PATH="$(pkg-config --variable=prefix openssl)/bin:$PATH"
    export PATH
    openssl version | grep -q '^OpenSSL 3\.' || {
        echo "Test PKI generation requires OpenSSL 3" >&2
        exit 1
    }
fi
mkdir "$1"
cd "$1"
cat > pki.cnf <<'EOF'
[req]
distinguished_name = dn
[dn]
[authority]
basicConstraints = critical, CA:true, pathlen:0
keyUsage = critical, keyCertSign, cRLSign
subjectKeyIdentifier = hash
[server]
basicConstraints = critical, CA:false
keyUsage = critical, digitalSignature, nonRepudiation, keyEncipherment, dataEncipherment
extendedKeyUsage = serverAuth
subjectAltName = DNS:localhost, IP:127.0.0.1, URI:urn:open62541.unconfigured.application
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid
[client]
basicConstraints = critical, CA:false
keyUsage = critical, digitalSignature, nonRepudiation, keyEncipherment, dataEncipherment
extendedKeyUsage = clientAuth
subjectAltName = URI:urn:ng-gateway:interop:client
subjectKeyIdentifier = hash
authorityKeyIdentifier = keyid
[ca]
default_ca = test
[test]
certificate = ca.crt
private_key = ca.key
database = index
default_md = sha256
default_crl_days = 2
crlnumber = crlnumber
EOF
openssl req -new -newkey rsa:2048 -nodes -sha256 -x509 -days 2 -config pki.cnf \
    -extensions authority -subj /CN=interop-root -keyout ca.key -out ca.crt
: > index
echo 01 > crlnumber
openssl ca -config pki.cnf -gencrl -out ca.crl
for role in server client; do
    openssl req -new -newkey rsa:2048 -nodes -sha256 -config pki.cnf \
        -subj "/CN=interop-$role" -keyout "$role.key" -out "$role.csr"
    openssl x509 -req -sha256 -days 2 -in "$role.csr" -CA ca.crt -CAkey ca.key \
        -CAcreateserial -extfile pki.cnf -extensions "$role" -out "$role.crt"
    openssl verify -CAfile ca.crt -CRLfile ca.crl -crl_check "$role.crt"
    openssl x509 -in "$role.crt" -outform DER -out "$role.der"
    openssl pkcs8 -in "$role.key" -topk8 -nocrypt -outform DER -out "$role-key.der"
done
rm ca.key ca.srl server.csr client.csr crlnumber crlnumber.old index pki.cnf
