#!/usr/bin/env python3
"""Checks skill directories as IOTI's discovery does (core/src/skills.rs `load` and `check`).

Usage: check.py <skill directory>...   Prints `ok` or the reason per directory; exits 1 when one fails.
"""
import os
import re
import sys

SKILL_FILE = "SKILL.md"
SKILL_MAX_BYTES = 20_000
READ_MAX_BYTES = 1 << 20
NAME = re.compile(r"^[a-z0-9][a-z0-9-]{0,63}$")
SECRET = re.compile(
    r"sk-(?:ant-|proj-)?[A-Za-z0-9_-]{20,}"
    r"|gh[pousr]_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{30,}"
    r"|glpat-[A-Za-z0-9_-]{20,}"
    r"|xox[abposr]-[A-Za-z0-9-]{10,}"
    r"|AKIA[0-9A-Z]{16}"
    r"|AIza[0-9A-Za-z_-]{35}"
    r"|-----BEGIN [A-Z ]*PRIVATE KEY-----"
)


def frontmatter(text):
    """Top-level scalars of the leading `---` block (plain, quoted, `|` and `>`), or None without one."""
    lines = text.lstrip("\ufeff").splitlines()
    if not lines or lines[0].rstrip() != "---":
        return None
    block = []
    for line in lines[1:]:
        if line in ("---", "..."):
            break
        block.append(line)
    else:
        return None
    out, i = {}, 0
    while i < len(block):
        line = block[i]
        i += 1
        if not line.strip() or line[0] in " \t#-" or ":" not in line:
            continue
        key, rest = line.split(":", 1)
        more = []
        while i < len(block) and (not block[i].strip() or block[i][0] in " \t"):
            more.append(block[i].strip())
            i += 1
        rest = rest.strip()
        if rest[:1] in ("|", ">"):
            value = (" " if rest[0] == ">" else "\n").join(m for m in more if m)
        else:
            value = " ".join([rest] + [m for m in more if m])
            if value[:1] in "\"'":
                value = value[1:].split(value[0])[0]
            elif " #" in value:
                value = value[: value.index(" #")]
        out[key.strip().strip("\"'")] = value.strip()
    return out


def is_link(path):
    st = os.lstat(path)
    return os.path.islink(path) or (os.path.isfile(path) and st.st_nlink > 1)


def problem(directory):
    directory = directory.rstrip(os.sep + (os.altsep or ""))
    dir_name = os.path.basename(directory)
    path = os.path.join(directory, SKILL_FILE)
    if not os.path.isfile(path):
        return f"no {SKILL_FILE}"
    for root, dirs, files in os.walk(directory):
        for entry in dirs + files:
            if is_link(os.path.join(root, entry)):
                return f"{os.path.relpath(os.path.join(root, entry), directory)} is a link"
    raw = open(path, "rb").read()
    if len(raw) > READ_MAX_BYTES:
        return f"{SKILL_FILE} is over {READ_MAX_BYTES} bytes"
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError:
        return f"{SKILL_FILE} is not UTF-8"
    fm = frontmatter(text)
    if fm is None:
        return "no frontmatter"
    name = fm.get("name") or dir_name
    description = " ".join(filter(None, [fm.get("description", ""), fm.get("when_to_use", "")]))
    description = re.sub(r"[<>`]", "", re.sub(r"\s+", " ", description)).strip()
    if not NAME.match(name):
        return "name must be lowercase letters, digits and hyphens, up to 64"
    if name != dir_name:
        return f"name `{name}` does not match the directory `{dir_name}`"
    if not description:
        return "no description"
    if len(raw) > SKILL_MAX_BYTES:
        return f"{SKILL_FILE} is {len(raw)} bytes; the limit is {SKILL_MAX_BYTES}"
    for root, _, files in os.walk(directory):
        for f in files:
            try:
                body = open(os.path.join(root, f), encoding="utf-8").read()
            except (UnicodeDecodeError, OSError):
                continue
            m = SECRET.search(body)
            if m:
                return f"{os.path.relpath(os.path.join(root, f), directory)} holds what looks like a secret (`{m.group()[:8]}…`)"
    return None


def main(dirs):
    if not dirs:
        print(__doc__.strip())
        return 2
    failed = False
    for d in dirs:
        p = problem(d)
        print(f"{d}: {p or 'ok'}")
        failed |= p is not None
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
