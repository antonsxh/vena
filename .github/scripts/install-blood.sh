#!/bin/bash
# Installs the Blood release that package.blood pins, checked against the hashes written here.
set -eu
version=0.0.22
grep -q "toolchain: \"$version\"" package.blood || { echo "package.blood pins another Blood than $version"; exit 1; }
case "$(uname -s)-$(uname -m)" in
    Linux-x86_64)
        archive=blood-$version-linux-x86_64.tar.gz
        sha256=f2189452575967f00d754e8a9c67dc6a915f9d8e8110b65514dcf52547e20b7b ;;
    Linux-aarch64)
        archive=blood-$version-linux-arm64.tar.gz
        sha256=2a40114ff137097ea3910351f8859762712af567d5d4387ccf92ed15071da468 ;;
    Darwin-arm64)
        archive=blood-$version-macos-arm64.tar.gz
        sha256=c25990eff1787df0a1be04a66173f5f46c32d0c9c90766ec3b28a70d6f17d5c4 ;;
    MINGW*-x86_64 | MSYS*-x86_64)
        archive=blood-$version-windows-x86_64.zip
        sha256=52292dd17861f8f33edab7b8f395e52487d184c5da01c6e2392d2cb2132cfbff ;;
    *) echo "there is no Blood for $(uname -sm)"; exit 1 ;;
esac
folder=$HOME/.local/blood
if [ ! -e "$folder/LICENSE" ]; then
    download=$(mktemp -d)
    curl -fsSL --retry 3 -o "$download/$archive" \
        "https://github.com/anomalyco/blood/releases/download/v$version/$archive"
    if command -v sha256sum >/dev/null; then check=sha256sum; else check="shasum -a 256"; fi
    (cd "$download" && echo "$sha256  $archive" | $check -c -)
    mkdir -p "$folder"
    case $archive in
        *.zip) 7z x -bso0 -o"$(cygpath -w "$folder")" "$download/$archive" ;;
        *) tar -xzf "$download/$archive" -C "$folder" ;;
    esac
fi
# The Windows archive keeps its programs in a folder of their own.
bin=$folder
[ ! -d "$folder/bin" ] || bin=$folder/bin
if command -v cygpath >/dev/null; then cygpath -w "$bin"; else echo "$bin"; fi >>"$GITHUB_PATH"
"$bin/blood" --version
