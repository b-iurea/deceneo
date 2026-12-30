"""The licences of everything that ends up inside the programs of Deceneo.

licences.py METADATA [FILE]

METADATA is what `cargo metadata` prints. Every crate that the released programs
are made of must have a licence of ALLOWED and the text of it. With FILE, the
texts are written there: they go with the programs, which are static and so carry
the code of others. Run by scripts/licences.sh, inside the build container.
"""

import collections
import html
import json
import pathlib
import re
import subprocess
import sys

PROGRAMS = ["deceneo-gateway", "deceneo-agent", "deceneo-ctl", "deceneo-dashboard"]

# What may be put in a program under Apache-2.0 and given away, asking for no more
# than its notice. Whoever adds one here has read it.
ALLOWED = {
    "0BSD",
    "Apache-2.0",
    "Apache-2.0 WITH LLVM-exception",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "ISC",
    "MIT",
    "Unicode-3.0",
    "Unlicense",
    "Zlib",
}

TEXT = re.compile(r"(UN)?LICEN[CS]E|COPYING|COPYRIGHT|NOTICE", re.IGNORECASE)


def allowed(expression):
    """Whether an SPDX expression lets us choose only licences of ALLOWED."""
    # Before SPDX the crates wrote MIT/Apache-2.0.
    words = re.findall(r"[()]|[^\s()]+", expression.replace("/", " OR "))

    def alternatives():
        good = together()
        while words and words[0] == "OR":
            words.pop(0)
            good = together() or good
        return good

    def together():
        good = one()
        while words and words[0] == "AND":
            words.pop(0)
            good = one() and good
        return good

    def one():
        word = words.pop(0)
        if word == "(":
            good = alternatives()
            if not words or words.pop(0) != ")":
                raise ValueError(expression)
            return good
        if words and words[0] == "WITH":
            words.pop(0)
            word += " WITH " + words.pop(0)
        return word in ALLOWED

    try:
        good = alternatives()
    except (IndexError, ValueError):
        return False
    return good and not words


def crates(metadata):
    """The crates of others in the programs. Those that only build or test stay out."""
    packages = {package["id"]: package for package in metadata["packages"]}
    needs = {node["id"]: node["deps"] for node in metadata["resolve"]["nodes"]}
    left = [id for id, package in packages.items() if package["name"] in PROGRAMS]
    if len(left) != len(PROGRAMS):
        sys.exit("error: not all the programs are in the metadata")
    found = set()
    while left:
        id = left.pop()
        if id not in found:
            found.add(id)
            kinds = lambda need: [kind["kind"] for kind in need["dep_kinds"]]
            left += [need["pkg"] for need in needs[id] if None in kinds(need)]
    others = [packages[id] for id in found if packages[id]["source"]]
    return sorted(others, key=lambda package: (package["name"], package["version"]))


def texts(package):
    directory = pathlib.Path(package["manifest_path"]).parent
    files = [file for file in directory.rglob("*") if file.is_file() and TEXT.match(file.name)]
    # Sources can have such names too.
    files = [file for file in files if file.suffix not in {".rs", ".c", ".h", ".py", ".toml"}]
    return [file.read_text(errors="replace").strip() for file in sorted(files)]


def plain(page):
    """The words of an HTML page."""
    page = re.sub(r"(?s)<(style|script).*?</\1>|<!--.*?-->", "", page)
    page = html.unescape(re.sub(r"<[^>]+>", "", page))
    lines = (line.rstrip() for line in page.splitlines())
    return re.sub(r"\n{3,}", "\n\n", "\n".join(lines)).strip()


def main():
    metadata = json.loads(pathlib.Path(sys.argv[1]).read_text())
    found = crates(metadata)
    wrong = []
    owners = collections.defaultdict(list)
    for package in found:
        name = f"{package['name']} {package['version']}"
        licence = package["license"] or "no licence"
        if not allowed(licence):
            wrong.append(f"{name}: {licence}, which is not in the list of scripts/licences.py")
        its = texts(package)
        if not its:
            wrong.append(f"{name}: it comes without the text of its licence")
        for text in its:
            owners[text].append(name)
    if wrong:
        sys.exit("error: " + "\nerror: ".join(wrong))
    print(f"{len(found)} crates of others in the programs, and all their licences may go with Apache-2.0")
    if len(sys.argv) < 3:
        return

    root = subprocess.run(["rustc", "--print", "sysroot"], check=True, capture_output=True, text=True)
    rust = pathlib.Path(root.stdout.strip()) / "share/doc/rust/COPYRIGHT-library.html"
    rule = "\n\n" + "=" * 78 + "\n"
    parts = [
        "The programs of Deceneo are static: each carries the code of others that it uses.\n"
        "Here is whose it is, and under which licence. Deceneo itself is under Apache-2.0,\n"
        "in the file LICENSE.\n\n"
        + "\n".join(f"{p['name']} {p['version']}: {p['license']}" for p in found)
        + "\n\nBeside the crates:\n\n"
        "The standard library of Rust: Apache-2.0 OR MIT, and more, below\n"
        "musl, the C library: MIT, below\n"
        "SQLite, inside libsqlite3-sys: in the public domain, https://sqlite.org/copyright.html\n"
        "The start-up objects of GCC (crtbegin.o, crtend.o): GPL-3.0-or-later WITH\n"
        "GCC-exception-3.1, the exception that lets them be part of any program"
    ]
    for text, names in sorted(owners.items(), key=lambda item: item[1]):
        parts.append("Of " + ", ".join(names) + ":\n\n" + text)
    parts.append("Of musl:\n\n" + pathlib.Path("/usr/share/doc/musl-dev/copyright").read_text().strip())
    parts.append("Of the standard library of Rust:\n\n" + plain(rust.read_text()))
    pathlib.Path(sys.argv[2]).write_text(rule.join(parts) + "\n")


if __name__ == "__main__":
    main()
