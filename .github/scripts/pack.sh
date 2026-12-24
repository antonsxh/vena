#!/bin/bash
# Packs the program that build.sh made into dist/, as it is released: an archive for every system,
# and a Debian package on Linux. Usage: pack.sh PLATFORM, such as linux-x86_64
set -eu
platform=$1
version=$(sed -n 's/^    version: "\(.*\)"$/\1/p' package.blood)
name=vena-v$version-$platform
program=vena
case $platform in
    linux-*) strip vena ;;
    # Apple's processors run only signed programs. Without a developer certificate, this is what
    # there is; it does not name anyone.
    macos-*) strip vena && codesign --force --sign - vena ;;
    windows-*) program=vena.exe ;;
esac
[ "$("./$program" --version)" = "vena $version" ]

rm -rf dist
mkdir -p "dist/$name"
if ! python=$(command -v python3); then python=python; fi
PYTHONUTF8=1 "$python" .github/scripts/licences.py ~/.local/blood/LICENSE ~/.local/blood/THIRD-PARTY-NOTICES.md \
    >"dist/$name/THIRD-PARTY-LICENCES.txt"
cp "$program" README.md LICENSE "dist/$name/"

case $platform in
    windows-*) (cd dist && 7z a -bso0 "$name.zip" "$name") ;;
    *) tar -czf "dist/$name.tar.gz" -C dist "$name" ;;
esac

if [[ $platform == linux-* ]]; then
    # The oldest C library that has every function the program asks for.
    glibc=$(objdump -T vena | grep -o 'GLIBC_[0-9.]*' | sort -uV | tail -1)
    arch=$(dpkg --print-architecture)
    root=$(mktemp -d)
    install -Dm755 vena "$root/usr/bin/vena"
    install -Dm644 -t "$root/usr/share/doc/vena" README.md "dist/$name/THIRD-PARTY-LICENCES.txt"
    install -Dm644 LICENSE "$root/usr/share/doc/vena/copyright"
    mkdir "$root/DEBIAN"
    cat >"$root/DEBIAN/control" <<CONTROL
Package: vena
Version: $version
Architecture: $arch
Maintainer: antonsxh <antonsxh@users.noreply.github.com>
Installed-Size: $(du -sk "$root/usr" | cut -f1)
Depends: libc6 (>= ${glibc#GLIBC_}), libgcc-s1, ca-certificates
Section: net
Priority: optional
Homepage: https://github.com/antonsxh/vena
Description: headless, end-to-end encrypted Matrix client for agents
 One program with a command line that speaks JSON, an MCP server for agents
 and a chat in the terminal.
CONTROL
    chmod 755 "$root"
    dpkg-deb --root-owner-group --build "$root" "dist/vena_${version}_$arch.deb"
    rm -r "$root"
fi
rm -r "dist/$name"
ls -l dist
