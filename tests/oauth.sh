#!/bin/bash
# Tests logging in with OAuth, against a Synapse that leaves accounts to Matrix Authentication Service.
# Needs synapse_homeserver and mas-cli's folder (MAS=...), and PostgreSQL's programs (PG_BIN=...).
set -eu
cd "$(dirname "$0")/.."
: "${MAS:?the folder with mas-cli and share/}" "${PG_BIN:?the folder with initdb and pg_ctl}"
port=${PORT:-8128}
mas_port=$((port + 1)) health_port=$((port + 2)) pg_port=$((port + 3)) plain_port=$((port + 4))
work=$(mktemp -d "${TMPDIR:-/tmp}/vena-oa-XXXXXX")
pids=()
finish() {
    status=$?
    [ ${#pids[@]} = 0 ] || kill "${pids[@]}" 2>/dev/null || true
    "$PG_BIN/pg_ctl" -D "$work/pg" -m immediate stop >/dev/null 2>&1 || true
    wait
    if [ $status = 0 ]; then rm -rf "$work"; else tail -n 15 "$work"/*.log; echo "logs: $work"; fi
}
trap finish EXIT

"$PG_BIN/initdb" -D "$work/pg" -U mas --auth=trust >"$work/pg-setup.log" 2>&1
"$PG_BIN/pg_ctl" -D "$work/pg" -l "$work/pg.log" -w start \
    -o "-p $pg_port -c listen_addresses=127.0.0.1 -c unix_socket_directories=''" >/dev/null
"$PG_BIN/createdb" -h 127.0.0.1 -p "$pg_port" -U mas mas

# Tokens are only ever revoked over HTTPS, so the accounts need a certificate, and vena has to trust it.
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj /CN=vena-test-ca \
    -addext keyUsage=critical,keyCertSign,cRLSign -keyout "$work/ca.key" -out "$work/ca.pem" 2>/dev/null
openssl req -newkey rsa:2048 -nodes -subj /CN=localhost -keyout "$work/tls.key" -out "$work/tls.csr" 2>/dev/null
openssl x509 -req -in "$work/tls.csr" -CA "$work/ca.pem" -CAkey "$work/ca.key" -CAcreateserial -days 2 \
    -extfile <(printf '%s\n' subjectAltName=DNS:localhost subjectKeyIdentifier=hash authorityKeyIdentifier=keyid) -out "$work/tls.pem" 2>/dev/null
# Python from 3.13 on is as strict as this.
openssl verify -x509_strict -CAfile "$work/ca.pem" "$work/tls.pem" >"$work/tls.log"
export SSL_CERT_FILE=$work/ca.pem

"$MAS/mas-cli" config generate >"$work/mas.yaml" 2>"$work/mas-setup.log"
sed -i -e "s|'\[::\]:8080'|'127.0.0.1:$mas_port'|" -e "s|http://\[::\]:8080/|https://localhost:$mas_port/|" \
    -e "s|port: 8081|port: $health_port|" -e "s|uri: postgresql://|uri: postgresql://mas@127.0.0.1:$pg_port/mas|" \
    -e "s|homeserver: localhost:8008|homeserver: localhost|" -e "s|http://localhost:8008/|http://localhost:$port/|" \
    "$work/mas.yaml"
# The same service twice: with TLS for people, without for Synapse next door.
python3 - "$work" "$plain_port" <<'LISTENERS'
import sys
work, port = sys.argv[1:]
text = open(f"{work}/mas.yaml").read()
start, end = text.index("  - name: web"), text.index("  - name: internal")
web = text[start:end]
plain = web.replace("name: web", "name: plain").replace(web.split("address: '")[1].split("'")[0], f"127.0.0.1:{port}")
tls = web.rstrip() + f"\n    tls: {{certificate_file: {work}/tls.pem, key_file: {work}/tls.key}}\n"
open(f"{work}/mas.yaml", "w").write(text[:start] + tls + plain + text[end:])
LISTENERS
secret=$(sed -n '/^matrix:/,$s/^  secret: //p' "$work/mas.yaml")

(cd "$work" && synapse_homeserver --server-name localhost --config-path "$work/hs.yaml" --data-directory "$work" \
    --generate-config --report-stats=no) >"$work/hs-setup.log" 2>&1
sed -i "s/port: 8008/port: $port/" "$work/hs.yaml"
cat >>"$work/hs.yaml" <<CONFIG

public_baseurl: http://localhost:$port/
matrix_authentication_service: {enabled: true, endpoint: "http://localhost:$plain_port/", secret: "$secret"}
CONFIG

(cd "$MAS" && exec ./mas-cli server --config "$work/mas.yaml") >"$work/mas.log" 2>&1 &
pids+=($!)
(cd "$work" && exec synapse_homeserver --config-path hs.yaml) >"$work/hs.log" 2>&1 &
pids+=($!)
for url in "https://localhost:$mas_port/.well-known/openid-configuration" "http://localhost:$port/health"; do
    for _ in $(seq 80); do
        curl -sf --cacert "$work/ca.pem" "$url" >/dev/null && break
        sleep 0.5
    done
done
(cd "$MAS" && ./mas-cli manage register-user --config "$work/mas.yaml" --yes --password correct-horse-battery \
    --email ada@example.org ada) >"$work/user.log" 2>&1
tests/oauth.py "http://localhost:$port" "https://localhost:$mas_port" ada correct-horse-battery
