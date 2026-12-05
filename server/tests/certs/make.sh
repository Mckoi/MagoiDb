#!/bin/sh
# Makes the certificates of the server's tests, in the directory named: `server.pem`, for
# `localhost` and 127.0.0.1, signed by `ca.pem`; `other-ca.pem` signs nothing here. It works in
# a temporary directory, where the two authorities' keys stay. Run with OpenSSL 1.1.1:
#
#     sh make.sh .
set -e
out=$(cd "$1" && pwd)
cd "$(mktemp -d)"
authority() {
    printf '[req]\ndistinguished_name=n\nx509_extensions=e\n[n]\n[e]\n%s\n%s\n' \
        'basicConstraints=critical,CA:TRUE' 'keyUsage=critical,keyCertSign' > conf
    openssl req -x509 -config conf -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
        -days 36500 -subj "/CN=dbserver tests: $1" -keyout "$1.key" -out "$1.pem"
}
authority ca
authority other-ca
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=localhost \
    -keyout server.key -out server.csr
printf 'basicConstraints=CA:FALSE\nsubjectAltName=DNS:localhost,IP:127.0.0.1\n' > conf
openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 36500 \
    -extfile conf -out server.pem
cp ca.pem other-ca.pem server.pem server.key "$out"
