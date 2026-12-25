#!/bin/bash
# Measures Vena against iamb, gomuks, matrix-commander and matrix-commander-rs, and prints the tables.
#
#   bench/run.sh [NAME=PROGRAM ...]      the builds of Vena to compare; by default vena=./vena
#
# Needs Linux on x86-64, Python 3.11 or newer with venv, curl, 2 GB of disk, 1 GB in /dev/shm (or BENCH_MEMORY=FOLDER) and
# the TCP ports 8218 to 8248 (or others from BENCH_PORT on). Everything it fetches and writes is in BENCH_DIR, by default
# a folder in the temporary one. The first time it builds the test data, about 20 minutes; a run
# takes about half an hour after that. The machine should have nothing else to do.
set -euo pipefail
cd "$(dirname "$0")/.."
work=${BENCH_DIR:-${TMPDIR:-/tmp}/vena-bench}
tools=$work/tools
mkdir -p "$tools"

get() { # name, address, checksum
    [ -e "$tools/$1" ] || curl -fsSL --retry 3 -o "$tools/$1" "$2"
    echo "$3  $tools/$1" | sha256sum -c --quiet
}
# The checksums are those GitHub shows for the files; gomuks publishes the same in sha256sums.txt.
get iamb.tar.gz https://github.com/ulyssa/iamb/releases/download/v0.13.1/iamb-0.13.1-x86_64-unknown-linux-musl.tar.gz \
    c612e8c5405f1c52fccc845b8c609936bbc5736be7fa2c20bf94185ed88a673a
get gomuks https://github.com/gomuks/gomuks/releases/download/v0.2612.0/gomuks-amd64 \
    7a34814a0a1a9f10948e7ba060540874b0c004fd3af10a4cdfb641ae4bc603a8
chmod 755 "$tools/gomuks"
get matrix-commander-rs https://github.com/8go/matrix-commander-rs/releases/download/v0.14.0/matrix-commander-rs.x86_64-unknown-linux-gnu \
    317f9ba710b3789d86a6ad6be5f780cefe911d6327aad767a9833ed3c6d93aab
chmod 755 "$tools/matrix-commander-rs"
[ -x "$tools/iamb/iamb" ] || { mkdir -p "$tools/iamb" && tar -xzf "$tools/iamb.tar.gz" -C "$tools/iamb" --strip-components 1; }
if [ ! -x "$tools/commander/bin/matrix-commander" ]; then
    python3 -m venv "$tools/commander"
    "$tools/commander/bin/pip" install --quiet matrix-commander==8.0.6
fi
if [ ! -x "$tools/synapse/bin/synapse_homeserver" ]; then
    python3 -m venv "$tools/synapse"
    "$tools/synapse/bin/pip" install --quiet matrix-synapse==1.167.1
fi
export PATH=$tools/synapse/bin:$PATH

venas=()
[ $# -gt 0 ] || set -- "vena=./vena"
for one in "$@"; do venas+=(--vena "${one%%=*}=$(realpath "${one#*=}")"); done
began=$(date +%s)
for account in small large; do
    python3 bench/bench.py "$work" "${venas[@]}" --iamb "$tools/iamb/iamb" --gomuks "$tools/gomuks" \
        --commander "$tools/commander/bin/matrix-commander" --commander-rs "$tools/matrix-commander-rs" \
        --account $account ${BENCH_OPTIONS:-}
done
python3 bench/report.py "$work/results.jsonl" "$began"
