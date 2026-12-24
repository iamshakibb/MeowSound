#!/usr/bin/env python3
"""Writes THIRD_PARTY_NOTICES for every crate linked into the shipped MeowSound binary.

Hundreds of crates ship the same few licenses, differing only in copyright lines and wrapping. Each
crate therefore keeps its own copyright lines and points to a shared copy of the license text.

Usage: third_party_notices.py <output-file>
"""
import json
import re
import subprocess
import sys
from pathlib import Path

ROOT_DIR = Path(__file__).resolve().parent.parent
SHIPPED_PACKAGE = "meow-sound-app"
LICENSE_FILE_RE = re.compile(r"^(LICEN[CS]E|COPYING|NOTICE|UNLICENSE|COPYRIGHT)", re.IGNORECASE)
COPYRIGHT_LINE_RE = re.compile(r"^\W*(?:portions\s+)?(?:copyright\b|\(c\)\s*\d|©)", re.IGNORECASE)
# License wording that merely starts with "copyright", and unfilled templates.
LICENSE_WORDING_RE = re.compile(
    r"copyright (?:notice|holder|owner|license|law|and\b|or\b|interest|statement)|[\[{<](?:yyyy|year)",
    re.IGNORECASE,
)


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
             if p["id"] in meta["workspace_members"] and p["name"] == SHIPPED_PACKAGE]
    if len(stack) != 1:
        sys.exit(f"error: expected workspace package {SHIPPED_PACKAGE}")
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


def split_copyright(text):
    """Returns the copyright lines of a license file and the remaining license text.

    A line that starts or continues a sentence on its neighbours stays in the text.
    """
    copyright_lines, body = [], []
    lines = text.splitlines()
    for line, following in zip(lines, lines[1:] + [""]):
        is_copyright = COPYRIGHT_LINE_RE.match(line) and not LICENSE_WORDING_RE.search(line)
        in_sentence = (
            line.strip()[:1].islower()
            or following.strip()[:1].islower()
            or re.search(r"(\b(and|or)|[:,])\s*$", line)
        )
        if is_copyright and not in_sentence:
            copyright_lines.append(line.strip())
        else:
            body.append(line.rstrip())
    return copyright_lines, "\n".join(body).strip()


def main():
    if len(sys.argv) != 2:
        sys.exit(__doc__.strip())
    pkgs, members = linked_packages(load_metadata())
    text_numbers = {}
    texts = []
    out = [
        "MeowSound includes the following third-party software. Each component is distributed under",
        "the numbered license texts it names, which follow the list.",
        "",
    ]
    for pkg in sorted(pkgs, key=lambda p: (p["name"], p["version"])):
        files = license_files(pkg)
        if pkg["id"] in members and not files:
            continue
        copyright_lines, numbers = [], []
        for path in files:
            lines, body = split_copyright(path.read_text(encoding="utf-8", errors="replace"))
            copyright_lines += lines
            key = " ".join(body.split())
            if not key:
                continue
            if key not in text_numbers:
                texts.append(body)
                text_numbers[key] = len(texts)
            numbers.append(text_numbers[key])
        license_id = pkg["license"] or pkg.get("license_file") or "unspecified"
        out.append(" | ".join(filter(None, [
            f"{pkg['name']} {pkg['version']}",
            license_id,
            pkg.get("repository"),
            f"texts {', '.join(map(str, dict.fromkeys(numbers)))}" if numbers
            else "no license file in the crate package, see the SPDX identifier",
        ])))
        out += [f"    {line}" for line in dict.fromkeys(copyright_lines)]
    for number, body in enumerate(texts, start=1):
        out += ["", f"===== License text {number} =====", body]
    Path(sys.argv[1]).write_text("\n".join(out) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
