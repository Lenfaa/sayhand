"""Write the licence texts of everything that is compiled into the program, for a binary release.

Needs Python and cargo. Usage: python third_party.py THIRD-PARTY-LICENSES.txt
"""
import json
import subprocess
import sys
from pathlib import Path

TARGET = "x86_64-pc-windows-msvc"
ROOT = Path(__file__).resolve().parent.parent


def packages():
    """The normal dependencies of the program, without those of its build scripts and tests."""
    cmd = ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", TARGET]
    meta = json.loads(subprocess.run(cmd, cwd=ROOT, capture_output=True, check=True).stdout)
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    root = meta["resolve"]["root"]
    seen, todo = set(), [root]
    while todo:
        i = todo.pop()
        if i not in seen:
            seen.add(i)
            todo += [d["pkg"] for d in nodes[i]["deps"] if any(k["kind"] is None for k in d["dep_kinds"])]
    return sorted((p for p in meta["packages"] if p["id"] in seen - {root}), key=lambda p: (p["name"], p["version"]))


def texts(folder):
    """Licence files of a package, and of the C library it brings along."""
    for place in [folder, folder / "upstream", folder / "opus"]:
        if place.is_dir():
            yield from (f for f in sorted(place.iterdir()) if f.is_file() and f.name.upper().startswith(("LICEN", "COPYING", "NOTICE", "COPYRIGHT")))


by_text = {}
missing = []
for p in packages():
    name = f"{p['name']} {p['version']} ({p['license'] or 'see text'})"
    found = [f.read_text("utf-8", "replace").strip() for f in texts(Path(p["manifest_path"]).parent)]
    if not found:
        missing.append(f"{name} {p['repository'] or ''}".strip())
    for t in found:
        by_text.setdefault(t, []).append(name)

parts = ["\n".join(names) + "\n\n" + text for text, names in sorted(by_text.items(), key=lambda x: x[1])]
if missing:
    parts.append("Without a licence file in the package; the licence is the one named here:\n\n" + "\n".join(missing))
Path(sys.argv[1]).write_text(("\n\n" + "=" * 100 + "\n\n").join(parts) + "\n", "utf-8", newline="\n")
print(f"{sum(map(len, by_text.values()))} texts, {len(missing)} packages without one")
