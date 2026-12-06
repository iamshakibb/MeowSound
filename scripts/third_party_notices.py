#!/usr/bin/env python3
"""Writes THIRD_PARTY_NOTICES for every crate linked into the shipped MeowSound binaries.

Usage: third_party_notices.py <output-file>
"""
import hashlib
import json
import re
import subprocess
import sys
from pathlib import Path

ROOT_DIR = Path(__file__).resolve().parent.parent
SHIPPED_PACKAGES = ("meow-sound-app", "meow-sound-cli")
LICENSE_FILE_RE = re.compile(r"^(LICEN[CS]E|COPYING|NOTICE|UNLICENSE|COPYRIGHT)", re.IGNORECASE)


def host_target():
    out = subprocess.check_output(["rustc", "-vV"], text=True)
    return next(line.split(": ", 1)[1] for line in out.splitlines() if line.startswith("host: "))


def load_metadata():
    out = subprocess.check_output(
        [
            "cargo", "metadata", "--format-version", "1", "--locked",
            "--manifest-path", str(ROOT_DIR / "Cargo.toml"),
            "--filter-platform", host_target(),
        ],
        text=True,
    )
    return json.loads(out)


def linked_packages(meta):
    packages = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    stack = [p["id"] for p in packages.values()
             if p["id"] in meta["workspace_members"] and p["name"] in SHIPPED_PACKAGES]
    if len(stack) != len(SHIPPED_PACKAGES):
        sys.exit(f"error: expected workspace packages {SHIPPED_PACKAGES}")
    seen = set()
    while stack:
        pkg_id = stack.pop()
        if pkg_id in seen:
            continue
        seen.add(pkg_id)
        for dep in nodes[pkg_id]["deps"]:
            if not any(k["kind"] is None for k in dep["dep_kinds"]):
                continue
            target_kinds = {kind for t in packages[dep["pkg"]]["targets"] for kind in t["kind"]}
            if "proc-macro" in target_kinds:
                continue
            stack.append(dep["pkg"])
    return [packages[i] for i in seen], set(meta["workspace_members"])


def license_files(pkg):
    pkg_dir = Path(pkg["manifest_path"]).parent
    files = sorted(p for p in pkg_dir.iterdir() if p.is_file() and LICENSE_FILE_RE.match(p.name))
    if pkg.get("license_file"):
        declared = (pkg_dir / pkg["license_file"]).resolve()
        if declared.is_file() and declared.parent == pkg_dir and declared not in files:
            files.append(declared)
    return files


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__.strip())
    pkgs, members = linked_packages(load_metadata())
    seen_texts = {}
    out = [
        "MeowSound includes the following third-party software.",
        "Each component is distributed under the license terms reproduced below.",
        "",
    ]
    for pkg in sorted(pkgs, key=lambda p: (p["name"], p["version"])):
        files = license_files(pkg)
        if pkg["id"] in members and not files:
            continue
        label = f"{pkg['name']} {pkg['version']}"
        out += ["=" * 79, label, f"License: {pkg['license'] or pkg.get('license_file') or 'unspecified'}"]
        if pkg.get("repository"):
            out.append(f"Source: {pkg['repository']}")
        if not files:
            out += ["(No license file shipped in the crate package; see the SPDX license identifier above.)", ""]
            continue
        for path in files:
            text = path.read_text(encoding="utf-8", errors="replace").strip()
            digest = hashlib.sha256(text.encode()).hexdigest()
            out += ["", f"--- {path.name} ---"]
            if digest in seen_texts:
                out.append(f"(Identical to {seen_texts[digest]} above.)")
            else:
                seen_texts[digest] = f"{path.name} of {label}"
                out.append(text)
        out.append("")
    Path(sys.argv[1]).write_text("\n".join(out) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
