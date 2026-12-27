"""Writes THIRD-PARTY-LICENSES.txt: which parts the finished app is made from, and their licences.

Run it in the project's folder whenever Cargo.lock has changed: python scripts/third-party.py
"""

import json
import re
import subprocess
from pathlib import Path

TARGET = "x86_64-pc-windows-msvc"
OUT = Path("THIRD-PARTY-LICENSES.txt")
LICENCE_FILE = re.compile(r"^(licen[sc]e|copying|copyright|notice|unlicense)", re.IGNORECASE)
LINE = "=" * 80


def cargo(*args):
    done = subprocess.run(["cargo", *args], capture_output=True, encoding="utf-8")
    if done.returncode:
        raise SystemExit(done.stderr)
    return done.stdout


def parts_of_the_app():
    """The name and version of everything that ends up in the exe."""
    tree = cargo("tree", "--locked", "--target", TARGET, "-e", "normal,no-proc-macro",
                 "--prefix", "none", "-f", "{p}")
    found = {tuple(line.split()[:2]) for line in tree.splitlines() if line.strip()}
    return {(name, version.lstrip("v")) for name, version in found if name != "soundboard"}


def licence_files(package):
    folder = Path(package["manifest_path"]).parent
    files = sorted(file for file in folder.iterdir() if file.is_file() and LICENCE_FILE.match(file.name))
    # Where there's a choice, MIT is the one taken.
    mit = [file for file in files if "mit" in file.name.lower()]
    if mit and re.search(r"\bOR\b|/", package["license"] or ""):
        files = mit
    # The fonts of egui have theirs beside them.
    return files + sorted(folder.glob("fonts/*.txt"))


def main():
    wanted = parts_of_the_app()
    metadata = json.loads(cargo("metadata", "--locked", "--format-version", "1", "--filter-platform", TARGET))
    packages = [p for p in metadata["packages"] if (p["name"], p["version"]) in wanted]
    packages.sort(key=lambda p: (p["name"].lower(), p["version"]))
    missing = wanted - {(p["name"], p["version"]) for p in packages}
    if missing:
        raise SystemExit(f"cargo metadata doesn't know {missing}")

    texts = {}
    rows = [("Rust's standard library", "MIT OR Apache-2.0", "https://github.com/rust-lang/rust"),
            ("Barlow Semi Condensed (font)", "OFL-1.1", "https://github.com/jpt/barlow")]
    texts[Path("assets/fonts/OFL.txt").read_text("utf-8").strip()] = ["Barlow Semi Condensed (font)"]
    without = []
    for package in packages:
        name = f"{package['name']} {package['version']}"
        source = package["repository"] or f"https://crates.io/crates/{package['name']}"
        rows.append((name, package["license"] or "see its text below", source))
        files = licence_files(package)
        if not files:
            authors = [re.sub(r"\s*<[^>]*>", "", author) for author in package["authors"]]
            without.append((name, ", ".join(authors) or "its contributors"))
        for file in files:
            text = file.read_text("utf-8", errors="replace").replace("\r\n", "\n").strip()
            names = texts.setdefault(text, [])
            if name not in names:
                names.append(name)

    out = ["The soundboard's own code is under the licence in LICENSE. The finished app also has the parts",
           "below in it. They belong to others and are under the licences named here. Where there is a",
           "choice with MIT in it, MIT is the one taken. The source of each part that comes from crates.io",
           "is at https://crates.io/crates/<name>/<version>, and it is used as it is there.", ""]
    wide = [max(len(row[column]) for row in rows) + 2 for column in (0, 1)]
    out += [f"{name:<{wide[0]}}{licence:<{wide[1]}}{source}".rstrip() for name, licence, source in rows]
    if without:
        out += ["", "These come without a licence text of their own. The text of each licence is at",
                "https://spdx.org/licenses/. They are by:", ""]
        out += [f"{name}: {authors}" for name, authors in without]
    for text, names in texts.items():
        out += ["", LINE, ", ".join(names), LINE, "", text]
    OUT.write_text("\n".join(out) + "\n", "utf-8", newline="\n")
    print(f"{OUT}: {len(rows)} parts, {len(texts)} texts, {len(without)} without one, "
          f"{OUT.stat().st_size // 1024} KB")


if __name__ == "__main__":
    main()
