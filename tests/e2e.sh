#!/bin/bash
# Runs every end-to-end test against a Synapse of its own, in groups that run side by side.
# Needs `synapse_homeserver` on the PATH, from `pip install matrix-synapse`.
set -eu
cd "$(dirname "$0")/.."
# macOS has a long path there, and a socket's may only have about 100 bytes.
[ "$(uname -s)" != Darwin ] || export TMPDIR=/tmp
port=${PORT:-8118}
export CAS_PORT=$((port + 2))
work=$(mktemp -d "${TMPDIR:-/tmp}/vena-hs-XXXXXX")

# Two servers, because one Synapse is one process and would keep all the groups waiting.
servers=()
trap 'kill "${servers[@]}" 2>/dev/null || true' EXIT
for n in 0 1; do
    hs=$work/hs$n
    mkdir "$hs"
    # From its own folder, because Synapse writes its log to the current one.
    (cd "$hs" && synapse_homeserver --server-name localhost --config-path "$hs/hs.yaml" --data-directory "$hs" \
        --generate-config --report-stats=no) >"$hs/setup.log" 2>&1 || { cat "$hs/setup.log"; exit 1; }
    sed -i.bak "s/port: 8008/port: $((port + n))/" "$hs/hs.yaml"
    cat >>"$hs/hs.yaml" <<'LIMITS'

# The generated file ends in a comment without a line break, hence the empty line above.
rc_message: {per_second: 1000, burst_count: 1000}
rc_login: {address: {per_second: 1000, burst_count: 1000}, account: {per_second: 1000, burst_count: 1000}, failed_attempts: {per_second: 1000, burst_count: 1000}}
rc_room_creation: {per_second: 1000, burst_count: 1000}
rc_joins: {local: {per_second: 1000, burst_count: 1000}}
rc_invites: {per_room: {per_second: 1000, burst_count: 1000}, per_user: {per_second: 1000, burst_count: 1000}}
LIMITS
    # Both would send people to the same provider, but only one test logs in with it.
    cat >>"$hs/hs.yaml" <<SSO
public_baseurl: http://localhost:$((port + n))/
cas_config: {enabled: true, server_url: "http://127.0.0.1:$CAS_PORT"}
SSO
    (cd "$hs" && exec synapse_homeserver --config-path hs.yaml) >"$hs/hs.log" 2>&1 &
    servers+=($!)
done
for n in 0 1; do
    for _ in $(seq 60); do
        curl -sf "http://localhost:$((port + n))/health" >/dev/null && break
        sleep 0.5
    done
done

groups=(
    "errors conversation first_message sending_twice inbox wait"
    "files many_processes killed_host rooms profile"
    "mcp mcp_limits recovery threads"
    "listen tui german spaces polls classic_sync"
    "verification moderation"
    "qr_verification sign_out"
    "unverified_senders"
    "read_again"
    "identity_change"
    "accounts sso sync_timeout"
    "packs"
    "serve serve_limits"
    "serve_many"
    "serve_start"
    "starting_over"
)
# A test in no group would never run, and nobody would notice.
missing=$(comm -23 <(sed -n 's/^def test_\([a-z0-9_]*\).*/\1/p' tests/e2e.py | sort) <(tr ' ' '\n' <<<"${groups[*]}" | sort))
[ -z "$missing" ] || { echo "in no group: $missing"; exit 1; }

pids=()
# Someone who is in a room and has no device that could read there.
for n in 0 1; do
    register_new_matrix_user -c "$work/hs$n/hs.yaml" -u ghost -p pw --no-admin "http://localhost:$((port + n))" >/dev/null &
    pids+=($!)
done
for i in "${!groups[@]}"; do
    for n in 1 2; do
        register_new_matrix_user -c "$work/hs$((i % 2))/hs.yaml" -u "g$i$n" -p pw --no-admin \
            "http://localhost:$((port + i % 2))" >/dev/null &
        pids+=($!)
    done
done
for pid in "${pids[@]}"; do wait "$pid"; done

pids=()
for i in "${!groups[@]}"; do
    url=http://localhost:$((port + i % 2))
    # shellcheck disable=SC2086
    SYNAPSE_DB=$work/hs$((i % 2))/homeserver.db tests/e2e.py "$url" "@g${i}1:localhost" pw "@g${i}2:localhost" pw ${groups[$i]} >"$work/$i.log" 2>&1 &
    pids+=($!)
done
status=0
for i in "${!groups[@]}"; do
    wait "${pids[$i]}" || status=1
    cat "$work/$i.log"
done
# The logs are only worth keeping when something went wrong.
if [ $status = 0 ]; then
    kill "${servers[@]}" && wait "${servers[@]}" 2>/dev/null || true
    rm -rf "$work"
else
    echo "logs: $work"
fi
exit $status
