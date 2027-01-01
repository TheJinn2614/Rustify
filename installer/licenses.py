"""Collects the licenses of everything that ends up in rustify.exe, which have to come with it.

    python installer/licenses.py LICENSES.txt
"""

import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TARGET = "x86_64-pc-windows-msvc"
LICENSE_FILE = re.compile(r"^(licen[cs]e|copying|notice|copyright|unlicense)", re.IGNORECASE)


def crates():
    """Every crate the app is built from, without what only builds or tests need."""
    command = ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", TARGET]
    found = json.loads(subprocess.run(command, cwd=ROOT, check=True, capture_output=True).stdout)
    packages = {package["id"]: package for package in found["packages"]}
    nodes = {node["id"]: node for node in found["resolve"]["nodes"]}
    start = found["resolve"]["root"]
    seen, todo = {start}, [start]
    while todo:
        for dependency in nodes[todo.pop()]["deps"]:
            normal = any(kind["kind"] is None for kind in dependency["dep_kinds"])
            if normal and dependency["pkg"] not in seen:
                seen.add(dependency["pkg"])
                todo.append(dependency["pkg"])
    return sorted((packages[i] for i in seen - {start}), key=lambda p: (p["name"], p["version"]))


def texts(package):
    folder = Path(package["manifest_path"]).parent
    files = [f for f in folder.iterdir() if f.is_file() and LICENSE_FILE.match(f.name)]
    for inside in ("LICENSES", "skia"):
        if (folder / inside).is_dir():
            files += [
                f
                for f in (folder / inside).iterdir()
                if f.is_file() and (inside == "LICENSES" or LICENSE_FILE.match(f.name))
            ]
    return [f.read_text("utf-8", "replace").strip() for f in sorted(files)]


def main():
    listed, by_text = [], {}
    for package in crates():
        name = f"{package['name']} {package['version']}"
        source = package["repository"] or f"https://crates.io/crates/{package['name']}"
        listed.append(f"{name}: {package['license'] or 'see below'}, {source}")
        for text in texts(package):
            by_text.setdefault(text, []).append(name)
    for name, file in [
        ("Inter, the font", ROOT / "assets/INTER-LICENSE.txt"),
        ("Lucide, the icons", ROOT / "ui/icons/LICENSE.txt"),
        ("Skia, which draws the glass, and the libraries in it", ROOT / "installer/skia-licenses.txt"),
        ("Rustify", ROOT / "LICENSE"),
    ]:
        by_text.setdefault(file.read_text("utf-8").strip(), []).append(name)

    line = "\n\n" + "=" * 80 + "\n"
    parts = [
        "Rustify is made with the work of many others. These are their licenses.\n"
        "Slint is used under its royalty-free license.\n\n" + "\n".join(listed)
    ]
    parts += [", ".join(names) + "\n\n" + text for text, names in by_text.items()]
    Path(sys.argv[1]).write_text(line.join(parts) + "\n", "utf-8")
    print(f"{len(listed)} crates, {len(by_text)} texts")


main()
