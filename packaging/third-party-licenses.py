#!/usr/bin/env python3
"""Collects the license texts of every crate in the program.

Usage: packaging/third-party-licenses.py OUTPUT [CARGO OPTIONS, such as --no-default-features]
"""

import json
import pathlib
import subprocess
import sys

output, options = pathlib.Path(sys.argv[1]), sys.argv[2:]


def cargo(*arguments):
    return subprocess.check_output(["cargo", *arguments, "--locked", *options], text=True)


# The tree has the enabled features applied. Build tools and tests are not part of the program.
tree = cargo("tree", "--edges=normal", "--prefix=none", "--format={p}")
used = {tuple(line.split()[:2]) for line in tree.splitlines() if line}
packages = [
    package
    for package in json.loads(cargo("metadata", "--format-version=1"))["packages"]
    if (package["name"], "v" + package["version"]) in used and package["source"]
]

texts, names, missing = {}, {}, []
for package in sorted(packages, key=lambda p: (p["name"], p["version"])):
    title = f"{package['name']} {package['version']} ({package['license'] or 'see text'})"
    folder = pathlib.Path(package["manifest_path"]).parent
    files = [
        path
        for pattern in ("LICEN[SC]E*", "licen[sc]e*", "COPYING*", "NOTICE*", "LICENSES/*")
        for path in sorted(folder.glob(pattern))
        if path.is_file()
    ]
    if not files:
        missing.append(f"{title}, {package['repository'] or 'no repository given'}")
    for path in files:
        text = path.read_text(encoding="utf-8", errors="replace").strip()
        key = " ".join(text.split())
        texts[key] = text
        names.setdefault(key, []).append(title)

rule = "=" * 80
with output.open("w", encoding="utf-8") as file:
    file.write("sRDP includes the following open source software.\n")
    for key, titles in sorted(names.items(), key=lambda item: item[1]):
        file.write(f"\n{rule}\n" + "\n".join(dict.fromkeys(titles)) + f"\n{rule}\n\n{texts[key]}\n")
    if missing:
        file.write(f"\n{rule}\nThese packages ship no license text. Where they offer the Apache License 2.0 it applies,\n"
            f"and its text is above.\n{rule}\n\n")
        file.write("\n".join(missing) + "\n")
print(f"{output}: {len(packages)} packages, {len(names)} texts, {len(missing)} without a text")
