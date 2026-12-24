#!/bin/bash
# Runs every end-to-end test against a Synapse of its own, in groups that run side by side.
# Needs `synapse_homeserver` on the PATH, from `pip install matrix-synapse`.
set -eu
cd "$(dirname "$0")/.."
# macOS has a long path there, and a socket's may only have about 100 bytes.
[ "$(uname -s)" != Darwin ] || export TMPDIR=/tmp
port=${PORT:-8118}
url=http://localhost:$port
work=$(mktemp -d "${TMPDIR:-/tmp}/vena-hs-XXXXXX")

# From its own folder, because Synapse writes its log to the current one.
(cd "$work" && synapse_homeserver --server-name localhost --config-path "$work/hs.yaml" --data-directory "$work" \
    --generate-config --report-stats=no) >"$work/setup.log" 2>&1 || { cat "$work/setup.log"; exit 1; }
sed -i.bak "s/port: 8008/port: $port/" "$work/hs.yaml"
cat >>"$work/hs.yaml" <<'LIMITS'

# The generated file ends in a comment without a line break, hence the empty line above.
rc_message: {per_second: 1000, burst_count: 1000}
rc_login: {address: {per_second: 1000, burst_count: 1000}, account: {per_second: 1000, burst_count: 1000}, failed_attempts: {per_second: 1000, burst_count: 1000}}
rc_room_creation: {per_second: 1000, burst_count: 1000}
rc_joins: {local: {per_second: 1000, burst_count: 1000}}
rc_invites: {per_room: {per_second: 1000, burst_count: 1000}, per_user: {per_second: 1000, burst_count: 1000}}
LIMITS
(cd "$work" && exec synapse_homeserver --config-path hs.yaml) >"$work/hs.log" 2>&1 &
server=$!
trap 'kill $server 2>/dev/null || true' EXIT
for _ in $(seq 60); do
    curl -sf "$url/health" >/dev/null && break
    sleep 0.5
done

groups=(
    "errors conversation sending_twice inbox wait"
    "files many_processes killed_host rooms profile"
    "mcp mcp_limits recovery threads"
    "listen tui spaces polls classic_sync"
    "verification moderation"
    "qr_verification sign_out"
)
# A test in no group would never run, and nobody would notice.
missing=$(comm -23 <(sed -n 's/^def test_\([a-z0-9_]*\).*/\1/p' tests/e2e.py | sort) <(tr ' ' '\n' <<<"${groups[*]}" | sort))
[ -z "$missing" ] || { echo "in no group: $missing"; exit 1; }

pids=()
for i in "${!groups[@]}"; do
    for n in 1 2; do
        register_new_matrix_user -c "$work/hs.yaml" -u "g$i$n" -p pw --no-admin "$url" >/dev/null
    done
    # shellcheck disable=SC2086
    tests/e2e.py "$url" "@g${i}1:localhost" pw "@g${i}2:localhost" pw ${groups[$i]} >"$work/$i.log" 2>&1 &
    pids+=($!)
done
status=0
for i in "${!groups[@]}"; do
    wait "${pids[$i]}" || status=1
    cat "$work/$i.log"
done
# The logs are only worth keeping when something went wrong.
if [ $status = 0 ]; then
    kill $server && wait $server 2>/dev/null || true
    rm -rf "$work"
else
    echo "logs: $work"
fi
exit $status
