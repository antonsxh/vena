#!/bin/bash
# Prints the id of the CI run on main that built and tested this commit, so that a release can
# publish its artifacts. Waits for one that is still going. Prints nothing, and says why on
# stderr, when there is nothing to take; the release then tests for itself.
# Needs gh, GH_TOKEN, GITHUB_REPOSITORY and GITHUB_SHA.
set -eu
repo=$GITHUB_REPOSITORY
sha=$GITHUB_SHA

# Not an error: whatever goes wrong here, the release can still test for itself.
nothing() {
    echo "no tested build of $sha: $1" >&2
    exit 0
}

query="event=push&branch=main&head_sha=$sha"
while :; do
    run=$(gh api "repos/$repo/actions/workflows/ci.yml/runs?$query" \
        --jq '.workflow_runs | max_by(.created_at) // empty | "\(.id) \(.status) \(.conclusion)"') ||
        nothing "GitHub did not list the runs"
    if [ -z "$run" ]; then
        # A tag pushed just after main can be here before the run is listed.
        ((SECONDS < 30)) || nothing "CI has no run for it on main"
        sleep 10
        continue
    fi
    read -r id status conclusion <<<"$run"
    [ "$status" != completed ] || break
    ((SECONDS < 3600)) || nothing "gave up waiting for run $id"
    echo "waiting for run $id ($status)" >&2
    sleep 15
done
[ "$conclusion" = success ] || nothing "run $id ended with $conclusion"

# Artifacts are kept for a while only, and a release needs every system.
names=$(gh api "repos/$repo/actions/runs/$id/artifacts?per_page=100" \
    --jq '.artifacts[] | select(.expired | not) | .name') ||
    nothing "GitHub did not list the artifacts of run $id"
for platform in linux-x86_64 linux-arm64 macos-arm64 windows-x86_64; do
    grep -qxF "vena-$platform" <<<"$names" || nothing "run $id no longer has vena-$platform"
done
echo "$id"
