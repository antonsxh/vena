#!/usr/bin/env python3
"""Prints the licences of everything linked into vena, for the release archive."""
import json, subprocess, sys
from pathlib import Path

host = next(line.split()[1] for line in subprocess.check_output(["rustc", "-vV"], text=True).splitlines()
            if line.startswith("host:"))
meta = json.loads(subprocess.check_output(
    ["cargo", "metadata", "--format-version", "1", "--locked", "--manifest-path", "rust/Cargo.toml",
     "--filter-platform", host]))
print("Vena links the following libraries. The source of each is at the address given.\n")
vena = next(p["version"] for p in meta["packages"] if p["name"] == "vena-ffi")
texts = {}
for package in sorted(meta["packages"], key=lambda p: p["name"]):
    if package["name"] == "vena-ffi":
        continue
    source = package["repository"] or f"https://crates.io/crates/{package['name']}"
    if package["source"] is None:
        # Not as published: what is linked is the copy in this repository.
        source = f"https://github.com/antonsxh/vena/tree/v{vena}/rust/vendor/{package['name']}"
    print(f"{package['name']} {package['version']}  {package['license'] or 'see its source'}  {source}")
    for file in sorted(Path(package["manifest_path"]).parent.iterdir()):
        if file.is_file() and file.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE")):
            texts.setdefault(file.read_text(errors="replace").strip(), []).append(package["name"])
for text, names in texts.items():
    print(f"\n{'=' * 80}\n{', '.join(sorted(set(names)))}\n{'=' * 80}\n\n{text}")
for file in sys.argv[1:]:
    print(f"\n{'=' * 80}\nBlood ({Path(file).name})\n{'=' * 80}\n\n{Path(file).read_text(errors='replace').strip()}")
