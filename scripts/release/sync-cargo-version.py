#!/usr/bin/env python3
"""Synchronize the package version across Cargo.toml and Cargo.lock.

Used during automated releases on a detached release commit so `da --version`,
`cargo build --release --locked`, and the tagged source tree all match the
planned SemVer version without modifying third-party dependency versions or
pushing commits back to `main`.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path
from typing import Optional, Sequence, Tuple

SEMVER_RE = re.compile(r"^(\d+)\.(\d+)\.(\d+)(?:-[0-9A-Za-z.-]+)?$")
SECTION_RE = re.compile(r"^\s*\[([^\]]+)\]\s*$")
NAME_LINE_RE = re.compile(r'^(\s*name\s*=\s*")([^"]+)("\s*(?:#.*)?)$')
VERSION_LINE_RE = re.compile(r'^(\s*version\s*=\s*")([^"]+)("\s*(?:#.*)?)$')
SOURCE_LINE_RE = re.compile(r'^\s*source\s*=\s*"')


def normalize_version(raw: str) -> str:
    """Strip an optional leading `v` and validate SemVer syntax."""
    version = raw.strip()
    if version.startswith("v"):
        version = version[1:]
    if not SEMVER_RE.match(version):
        raise ValueError(f"Invalid SemVer version: {raw!r}")
    return version


def update_cargo_toml_text(text: str, new_version: str) -> Tuple[str, str, str]:
    """Update `[package].version` in Cargo.toml text.

    Returns `(updated_text, package_name, old_version)`.
    """
    lines = text.splitlines()
    in_package = False
    package_name = ""
    old_version = ""
    updated = False
    out: list[str] = []

    for line in lines:
        sec_match = SECTION_RE.match(line)
        if sec_match:
            in_package = sec_match.group(1).strip() == "package"
            out.append(line)
            continue

        if in_package:
            if not package_name:
                name_match = NAME_LINE_RE.match(line)
                if name_match:
                    package_name = name_match.group(2)
            if not updated:
                ver_match = VERSION_LINE_RE.match(line)
                if ver_match:
                    old_version = ver_match.group(2)
                    line = f"{ver_match.group(1)}{new_version}{ver_match.group(3)}"
                    updated = True
        out.append(line)

    if not package_name:
        raise ValueError("Could not find `[package]` `name` in Cargo.toml")
    if not updated:
        raise ValueError("Could not find `[package]` `version` in Cargo.toml")

    return ("\n".join(out) + "\n", package_name, old_version)


def update_cargo_lock_text(text: str, package_name: str, new_version: str) -> Tuple[str, str]:
    """Update the local workspace `[[package]]` entry in Cargo.lock text.

    Matches only a `[[package]]` block whose `name` equals `package_name` and
    that has no `source = "..."` line (ensuring registry crates are never touched).
    Returns `(updated_text, old_version)`.
    """
    lines = text.splitlines()
    blocks: list[list[str]] = []
    current: list[str] = []

    for line in lines:
        if line.strip() == "[[package]]" and current:
            blocks.append(current)
            current = [line]
        else:
            current.append(line)
    if current:
        blocks.append(current)

    old_version = ""
    matches = 0
    for block in blocks:
        if not block or block[0].strip() != "[[package]]":
            continue
        block_name = ""
        has_source = False
        version_idx: Optional[int] = None
        for idx, line in enumerate(block):
            if not block_name:
                m_name = NAME_LINE_RE.match(line)
                if m_name:
                    block_name = m_name.group(2)
            if SOURCE_LINE_RE.match(line):
                has_source = True
            if version_idx is None and VERSION_LINE_RE.match(line):
                version_idx = idx
        if block_name == package_name and not has_source:
            if version_idx is None:
                raise ValueError(f"Package `{package_name}` in Cargo.lock is missing a `version` line")
            ver_match = VERSION_LINE_RE.match(block[version_idx])
            assert ver_match is not None
            old_version = ver_match.group(2)
            block[version_idx] = f"{ver_match.group(1)}{new_version}{ver_match.group(3)}"
            matches += 1

    if matches == 0:
        raise ValueError(f"Could not find local package `{package_name}` in Cargo.lock")
    if matches > 1:
        raise ValueError(f"Found multiple local `{package_name}` entries in Cargo.lock")

    merged = [line for block in blocks for line in block]
    return ("\n".join(merged) + "\n", old_version)


def sync_cargo_version(repo: Path, version: str) -> Tuple[str, str, str]:
    """Update Cargo.toml and Cargo.lock in `repo` to `version`.

    Returns `(package_name, old_version, normalized_version)`.
    """
    normalized = normalize_version(version)
    toml_path = repo / "Cargo.toml"
    lock_path = repo / "Cargo.lock"

    if not toml_path.exists():
        raise FileNotFoundError(f"Missing Cargo.toml at {toml_path}")

    toml_text = toml_path.read_text(encoding="utf-8")
    updated_toml, package_name, old_toml_ver = update_cargo_toml_text(toml_text, normalized)
    toml_path.write_text(updated_toml, encoding="utf-8", newline="\n")

    if lock_path.exists():
        lock_text = lock_path.read_text(encoding="utf-8")
        updated_lock, _ = update_cargo_lock_text(lock_text, package_name, normalized)
        lock_path.write_text(updated_lock, encoding="utf-8", newline="\n")

    return (package_name, old_toml_ver, normalized)


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = argparse.ArgumentParser(
        description="Synchronize package version in Cargo.toml and Cargo.lock"
    )
    parser.add_argument("--version", required=True, help="Target SemVer version (e.g. 0.2.0 or v0.2.0)")
    parser.add_argument("--repo", default=".", help="Repository root containing Cargo.toml")
    args = parser.parse_args(argv)

    try:
        pkg, old_ver, new_ver = sync_cargo_version(Path(args.repo).resolve(), args.version)
    except (ValueError, FileNotFoundError) as exc:
        print(f"sync-cargo-version: {exc}", file=sys.stderr)
        return 1

    print(f"Synced {pkg}: {old_ver} -> {new_ver}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
