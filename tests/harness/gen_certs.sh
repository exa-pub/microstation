#!/bin/sh
# A throw-away PKI for the TLS tests: a test CA (compiled into the *test* firmware image as an
# extra trust root), a server certificate it signed for the address the device connects to,
# and an unrelated "rogue" CA with its own server certificate. Keys never leave this directory.
#   gen_certs.sh DIR HOST_IP
set -e
DIR=$1; IP=$2
mkdir -p "$DIR"; cd "$DIR"
[ -f test_ca.pem ] && [ -f server.pem ] && [ -f rogue_server.pem ] && [ "$(cat ip 2>/dev/null)" = "$IP" ] && exit 0
for ca in test rogue; do
    openssl req -x509 -newkey rsa:2048 -nodes -days 3650 -subj "/CN=station $ca CA" \
        -keyout ${ca}_ca.key -out ${ca}_ca.pem 2>/dev/null
done
printf 'subjectAltName=IP:%s,DNS:station.test\n' "$IP" > san.cnf
mk() { # name ca
    openssl req -newkey rsa:2048 -nodes -subj "/CN=$IP" -keyout $1.key -out $1.csr 2>/dev/null
    openssl x509 -req -in $1.csr -CA $2_ca.pem -CAkey $2_ca.key -CAcreateserial -days 3650 \
        -extfile san.cnf -out $1.pem 2>/dev/null
}
mk server test
mk rogue_server rogue
echo "$IP" > ip
chmod 600 ./*.key
