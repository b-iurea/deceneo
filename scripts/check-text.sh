#!/usr/bin/env bash
# Checks of the text that the repository publishes. It reads only what git
# knows (`git ls-files`), so a file that is not added yet is not looked at.
#
# 1. Every relative link of the documents points to a file that exists, and
#    every `file#section` to a heading that exists, as GitHub writes it.
# 2. Every path of the repository named in the documents (`scripts/...`,
#    `deploy/...`, `docs/...`, `crates/...`, `docker/...`), in a command or in
#    the running text, exists. A path of a document in a comment of the code
#    too.
# 3. Nothing but .gitignore names the folder of the working notes.
# 4. No IPv4 address outside the ones made for examples: 192.0.2.0/24,
#    198.51.100.0/24, 203.0.113.0/24, 127.0.0.0/8, 0.0.0.0 and 255.255.255.255,
#    and the private blocks written as blocks (10.0.0.0/8, 100.64.0.0/10,
#    172.16.0.0/12, 192.168.0.0/16, 169.254.0.0/16), which a rule may need to
#    name. A number that is not an address (192.0.2.256) is not looked at.
#
# It holds no name and no address of anybody: it is a list of what is allowed,
# and what is not on it fails. Usage: scripts/check-text.sh
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

exec python3 -I - "$root" <<'PY'
import glob
import ipaddress
import os
import re
import subprocess
import sys

root = sys.argv[1]
tracked = subprocess.run(
    ["git", "ls-files", "-z"], check=True, capture_output=True
).stdout.decode().split("\0")
tracked = [name for name in tracked if name and os.path.isfile(name)]

problems = []


def problem(where, what):
    problems.append(f"{where}: {what}")


def text_of(name):
    with open(name, "rb") as handle:
        data = handle.read()
    if b"\0" in data:
        return None
    try:
        return data.decode("utf-8")
    except UnicodeDecodeError:
        return None


texts = {}
for name in tracked:
    text = text_of(name)
    if text is not None:
        texts[name] = text
documents = sorted(name for name in texts if name.endswith(".md"))

FENCE = re.compile(r"^\s*(```|~~~)")


def outside_fences(text):
    """The lines of a document that are not inside a code block, with numbers."""
    inside = False
    for number, line in enumerate(text.split("\n"), 1):
        if FENCE.match(line):
            inside = not inside
            continue
        if not inside:
            yield number, line


def slug(heading):
    heading = re.sub(r"!?\[([^\]]*)\]\([^)]*\)", r"\1", heading)
    heading = re.sub(r"<[^>]+>", "", heading)
    heading = heading.replace("`", "").replace("*", "")
    heading = re.sub(r"[^\w\- ]", "", heading.strip().lower())
    return heading.replace(" ", "-")


anchors_of = {}


def anchors(name):
    if name not in anchors_of:
        seen, found = {}, set()
        for _, line in outside_fences(texts[name]):
            match = re.match(r"^#{1,6}\s+(.*?)\s*#*\s*$", line)
            if not match:
                continue
            base = slug(match.group(1))
            count = seen.get(base, 0)
            seen[base] = count + 1
            found.add(base if count == 0 else f"{base}-{count}")
        anchors_of[name] = found
    return anchors_of[name]


# 1. Links.
LINK = re.compile(r"\]\(\s*<?([^)\s>]+)>?(?:\s+\"[^\"]*\")?\s*\)")
for name in documents:
    for number, line in outside_fences(texts[name]):
        line = re.sub(r"`[^`]*`", "", line)
        for target in LINK.findall(line):
            if re.match(r"^[a-z][a-z0-9+.-]*:", target):
                continue
            path, _, section = target.partition("#")
            where = f"{name}:{number}"
            if path == "":
                found = name
            else:
                base = root if path.startswith("/") else os.path.dirname(os.path.join(root, name))
                found = os.path.relpath(os.path.normpath(os.path.join(base, path.lstrip("/"))), root)
                if found.startswith("..") or not os.path.exists(found):
                    problem(where, f"the link {target} points to nothing")
                    continue
            if section:
                if found not in texts or not found.endswith(".md"):
                    problem(where, f"the link {target} names a section of what is not a document")
                elif section not in anchors(found):
                    problem(where, f"the link {target} names a section that does not exist")

# 2. Paths of the repository named in the text.
PATH = re.compile(r"(?<![\w/.~$-])((?:deploy|scripts|docs|crates|docker|\.github)/[\w./*+-]*[\w*/])")
for name in documents:
    for number, line in enumerate(texts[name].split("\n"), 1):
        for path in PATH.findall(line):
            if not glob.glob(path):
                problem(f"{name}:{number}", f"{path} does not exist")
DOCUMENT_PATH = re.compile(r"(?<![\w/.~$-])(docs/[\w./-]*\w\.(?:md|svg))")
for name, text in texts.items():
    if name.endswith(".md"):
        continue
    for number, line in enumerate(text.split("\n"), 1):
        for path in DOCUMENT_PATH.findall(line):
            if not os.path.exists(path):
                problem(f"{name}:{number}", f"{path} does not exist")

# 3. The working notes (the name is built here so that this file does not say it).
NOTES = "." + "super" + "powers"
for name, text in texts.items():
    if name == ".gitignore":
        continue
    for number, line in enumerate(text.split("\n"), 1):
        if NOTES in line or NOTES[1:] in line:
            problem(f"{name}:{number}", "names the folder of the working notes")

# 4. Addresses.
EXAMPLES = [ipaddress.ip_network(net) for net in (
    "192.0.2.0/24", "198.51.100.0/24", "203.0.113.0/24", "127.0.0.0/8",
    "255.255.255.255/32",
)]
BLOCKS = {
    "10.0.0.0/8", "100.64.0.0/10", "172.16.0.0/12", "192.168.0.0/16", "169.254.0.0/16",
}
ADDRESS = re.compile(r"(?<![\w.])(\d{1,3}(?:\.\d{1,3}){3})(?:/(\d{1,2}))?(?![\w]|\.\d)")
for name, text in texts.items():
    if name == "Cargo.lock":
        continue
    for number, line in enumerate(text.split("\n"), 1):
        for address, prefix in ADDRESS.findall(line):
            if any(int(octet) > 255 for octet in address.split(".")):
                continue
            if address == "0.0.0.0" or (prefix and f"{address}/{prefix}" in BLOCKS):
                continue
            if prefix:
                if int(prefix) > 32:
                    continue
                network = ipaddress.ip_network(f"{address}/{prefix}", strict=False)
                if any(network.subnet_of(example) for example in EXAMPLES):
                    continue
            elif any(ipaddress.ip_address(address) in example for example in EXAMPLES):
                continue
            problem(f"{name}:{number}", f"the address {address}{'/' + prefix if prefix else ''} is not one of the examples")

if problems:
    unique = sorted(set(problems))
    print("\n".join(unique))
    print(f"\ncheck-text: {len(unique)} problem(s)", file=sys.stderr)
    sys.exit(1)
print(f"check-text: {len(documents)} documents, {len(texts)} text files, no problem")
PY
