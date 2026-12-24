#!/bin/bash
# Installs the Blood release that package.blood pins, checked against the hash written here.
set -eu
version=0.0.22
sha256=f2189452575967f00d754e8a9c67dc6a915f9d8e8110b65514dcf52547e20b7b
grep -q "toolchain: \"$version\"" package.blood || { echo "package.blood pins another Blood than $version"; exit 1; }
folder=$HOME/.local/blood
if [ ! -x "$folder/blood" ]; then
    archive=$(mktemp)
    curl -fsSL --retry 3 -o "$archive" \
        "https://github.com/anomalyco/blood/releases/download/v$version/blood-$version-linux-x86_64.tar.gz"
    echo "$sha256  $archive" | sha256sum -c -
    mkdir -p "$folder"
    tar -xzf "$archive" -C "$folder"
fi
echo "$folder" >>"$GITHUB_PATH"
"$folder/blood" --version
