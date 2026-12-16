#!/usr/bin/env python3
"""Repository rules that no compiler or linter checks. Run from anywhere:
python3 scripts/check-conventions.py

- Markdown refers only to files, directories and make targets that exist.
- Raw calls to the control plane go to /v1; only /, /ui, /swagger-ui and
  /api-docs are served at the root.
- versions/cloud-hypervisor-version is the release the Cloud Hypervisor SDK
  tag in qarax-node/Cargo.toml was generated from.
- TestDatabase in qarax/src/ is only used inside `mod db_tests` so fast
  unit tests stay free of PostgreSQL.
"""

import os
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
errors = []


def tracked(*pathspecs):
    out = subprocess.run(
        ["git", "ls-files", "-z", "--", *pathspecs],
        cwd=ROOT,
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    return [ROOT / p for p in out.split("\0") if p]


# Instructions for coding agents: any path with an extension in them must
# resolve. Other docs also name paths on the reader's machine, so only paths
# under a directory of the repository (or of the doc) are checked there.
AGENT_DOCS = ("AGENTS.md", ".claude/", ".agents/", ".github/copilot-instructions.md")


def exists(path, doc):
    if (ROOT / path).exists() or (doc.parent / path).exists():
        return True
    # Build outputs (gitignored) are fine to mention.
    candidates = [path, os.path.relpath(os.path.normpath(doc.parent / path), ROOT)]
    return any(subprocess.run(["git", "check-ignore", "-q", c], cwd=ROOT).returncode == 0 for c in candidates)


def check_markdown_references():
    targets = set(re.findall(r"^([A-Za-z0-9_-]+):", (ROOT / "Makefile").read_text(), re.M))
    top_level = {p.name for p in ROOT.iterdir()}
    # The changelog records files and targets that later went away. A tracked
    # doc deleted in the working tree has nothing left to check.
    docs = [d for d in tracked("*.md") if d.name != "CHANGELOG.md" and d.exists()]
    for doc in docs:
        rel = doc.relative_to(ROOT)
        roots = top_level | {p.name for p in doc.parent.iterdir()}
        strict = str(rel).startswith(AGENT_DOCS)
        for n, line in enumerate(doc.read_text().splitlines(), 1):
            for code in re.findall(r"`([^`]+)`", line):
                for target in re.findall(r"(?:^|[\s;&|(])make ([a-z][\w*-]*)", code):
                    if "*" not in target and target not in targets:
                        errors.append(f"{rel}:{n}: `make {target}`: no such Makefile target")
                for word in code.split():
                    path = re.sub(r":\d+(-\d+)?$", "", word.removeprefix("./"))
                    if (
                        "/" in path
                        and (path.split("/")[0] in roots or (strict and re.search(r"\.[a-z]+$", path)))
                        and re.search(r"(\.\w+|/)$", path)
                        and not re.search(r"[*<>{}$~]|\.\.\.|^/|//", path)
                        and not exists(path, doc)
                    ):
                        errors.append(f"{rel}:{n}: `{word}` does not exist")
            for link in re.findall(r"\]\(([^)\s]+)\)", line):
                if re.match(r"[a-z]+:|#", link):
                    continue
                if not (doc.parent / link.split("#")[0]).exists():
                    errors.append(f"{rel}:{n}: link target {link} does not exist")


def check_api_prefix():
    url = re.compile(r"(?:\$\{|\$|\{)(?:QARAX_URL|SERVER)\}?/([A-Za-z0-9_-]*)|(?:localhost|127\.0\.0\.1):8000/([A-Za-z0-9_-]*)")
    at_root = {"", "v1", "ui", "swagger-ui", "api-docs"}
    for f in tracked("hack", "scripts", "e2e"):
        if f.suffix not in (".sh", ".py"):
            continue
        for n, line in enumerate(f.read_text().splitlines(), 1):
            for match in url.finditer(line):
                segment = match.group(1) if match.group(1) is not None else match.group(2)
                if segment not in at_root:
                    errors.append(f"{f.relative_to(ROOT)}:{n}: API call outside /v1: {match.group(0)}")


def check_hypervisor_sdk():
    version = (ROOT / "versions/cloud-hypervisor-version").read_text().strip()
    cargo = (ROOT / "qarax-node/Cargo.toml").read_text()
    pin = re.search(r'^cloud-hypervisor-sdk = \{[^}]*tag = "([^"]+)"', cargo, re.M)
    if not pin:
        errors.append("qarax-node/Cargo.toml: no cloud-hypervisor-sdk dependency pinned by tag")
        return
    tag = pin.group(1)
    if tag != f"{version}.0":
        errors.append(
            f"qarax-node/Cargo.toml pins cloud-hypervisor-sdk {tag}, "
            f"but versions/cloud-hypervisor-version is {version} (expected tag {version}.0)"
        )


def check_db_test_isolation():
    # rustfmt (the fmt check) puts a top-level module's `mod name {` and its
    # closing `}` alone at column 0 and indents everything between them, so
    # braces in strings and comments can't throw this off.
    for f in tracked("qarax/src"):
        if (
            f.suffix != ".rs"
            or f.name == "test_support.rs"
            or "db_tests" in f.with_suffix("").parts  # `mod db_tests;` in a file of its own
            or not f.exists()
        ):
            continue
        module = None
        for n, line in enumerate(f.read_text().splitlines(), 1):
            m = re.match(r"(?:pub(?:\([^)]*\))? )?mod (\w+) \{$", line)
            if m:
                module = m.group(1)
            elif line == "}":
                module = None
            elif module != "db_tests" and re.search(r"\bTestDatabase\b", line):
                errors.append(
                    f"{f.relative_to(ROOT)}:{n}: TestDatabase must be inside `mod db_tests` "
                    "(so `--tier fast` runs without Postgres)"
                )


check_markdown_references()
check_api_prefix()
check_hypervisor_sdk()
check_db_test_isolation()
for e in errors:
    print(e)
sys.exit(1 if errors else 0)
