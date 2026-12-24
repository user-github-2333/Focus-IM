#!/usr/bin/env python3
"""Compute the next numeric release version and update version metadata.

The in-app updater only accepts stable numeric SemVer releases that are strictly
newer than the running version, so fork releases use consecutive X.Y.Z versions.
"""

import os
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PACKAGE_NAME = "multi-open-wechat"


def parse_version(raw: str) -> tuple[int, int, int]:
    text = raw.strip().strip('"\'')
    text = re.sub(r"^[vV]", "", text)
    match = re.match(r"^(\d+)\.(\d+)\.(\d+)(?:[-+].*)?$", text)
    if not match:
        raise ValueError(f"无法解析版本号: {raw!r}")
    return tuple(int(part) for part in match.groups())


def format_version(version: tuple[int, int, int]) -> str:
    return ".".join(str(part) for part in version)


def package_heading_index(lines: list[str]) -> int:
    for index, line in enumerate(lines):
        if line.strip() == "[package]":
            return index
    raise ValueError("Cargo.toml 中未找到 [package] 段")


def read_toml_version(text: str, source: str) -> tuple[int, int, int]:
    lines = text.splitlines(keepends=True)
    start = package_heading_index(lines)
    for line in lines[start + 1 :]:
        stripped = line.strip()
        if stripped.startswith("["):
            break
        match = re.match(r'^version\s*=\s*"([^"]+)"', stripped)
        if match:
            return parse_version(match.group(1))
    raise ValueError(f"{source} 中未找到 package version")


def git_show(spec: str) -> str | None:
    try:
        return subprocess.check_output(
            ["git", "show", spec], text=True, encoding="utf-8", stderr=subprocess.DEVNULL
        )
    except Exception:
        return None


def update_toml_version(path: Path, version: str) -> None:
    text = path.read_text(encoding="utf-8")
    lines = text.splitlines(keepends=True)
    start = package_heading_index(lines)
    for index in range(start + 1, len(lines)):
        stripped = lines[index].strip()
        if stripped.startswith("["):
            break
        new_line, count = re.subn(
            r'^(version\s*=\s*")[^"]+(")',
            lambda match: match.group(1) + version + match.group(2),
            lines[index],
            count=1,
        )
        if count:
            lines[index] = new_line
            path.write_text("".join(lines), encoding="utf-8", newline="")
            return
    raise ValueError(f"{path} 中未找到 package version")


def update_lock_version(path: Path, version: str) -> None:
    text = path.read_text(encoding="utf-8")
    lines = text.splitlines(keepends=True)
    in_package = False
    is_target = False
    for index, line in enumerate(lines):
        stripped = line.strip()
        if stripped == "[[package]]":
            in_package = True
            is_target = False
            continue
        if in_package and stripped.startswith("name = "):
            is_target = stripped == f'name = "{PACKAGE_NAME}"'
            continue
        if in_package and is_target and stripped.startswith("version = "):
            new_line, count = re.subn(
                r'^(version\s*=\s*")[^"]+(")',
                lambda match: match.group(1) + version + match.group(2),
                line,
                count=1,
            )
            if count:
                lines[index] = new_line
                path.write_text("".join(lines), encoding="utf-8", newline="")
                return
    raise ValueError(f"{path} 中未找到 {PACKAGE_NAME} 的 version")


def update_rc_version(path: Path, version: tuple[int, int, int]) -> None:
    text = path.read_text(encoding="utf-8")
    lines = text.splitlines(keepends=True)
    dotted = format_version(version)
    comma = f"{version[0]},{version[1]},{version[2]},0"
    replacements = [
        (r"^(\s*FILEVERSION\s+)\d+,\d+,\d+(?:,\d+)?", comma),
        (r"^(\s*PRODUCTVERSION\s+)\d+,\d+,\d+(?:,\d+)?", comma),
        (
            r'^(\s*VALUE\s+"FileVersion"\s*,\s*")[^"]+(")',
            f"{dotted}.0",
        ),
        (
            r'^(\s*VALUE\s+"ProductVersion"\s*,\s*")[^"]+(")',
            dotted,
        ),
    ]
    seen: set[str] = set()
    for index, line in enumerate(lines):
        for pattern, value in replacements:
            new_line, count = re.subn(
                pattern,
                lambda match, value=value: match.group(1)
                + value
                + (match.group(2) if match.lastindex and match.lastindex >= 2 else ""),
                line,
                count=1,
            )
            if count:
                lines[index] = new_line
                seen.add(pattern)
                break
    if len(seen) != len(replacements):
        raise ValueError(f"{path} 中缺少版本资源字段")
    path.write_text("".join(lines), encoding="utf-8", newline="")


def main() -> int:
    cargo_path = ROOT / "Cargo.toml"
    lock_path = ROOT / "Cargo.lock"
    rc_path = ROOT / "src" / "app.rc"
    current = read_toml_version(cargo_path.read_text(encoding="utf-8"), "Cargo.toml")

    candidates = [("Cargo.toml", current)]

    upstream_version = None
    upstream_toml = git_show("upstream/main:Cargo.toml")
    if upstream_toml:
        upstream_version = read_toml_version(upstream_toml, "upstream/main:Cargo.toml")
        candidates.append(("upstream/main Cargo.toml", upstream_version))

    latest_tag = os.environ.get("LATEST_RELEASE_TAG", "").strip()
    if latest_tag:
        candidates.append((f"latest release {latest_tag}", parse_version(latest_tag)))

    base_source, base = max(candidates, key=lambda item: item[1])
    next_version = (base[0], base[1], base[2] + 1)
    next_text = format_version(next_version)

    update_toml_version(cargo_path, next_text)
    update_lock_version(lock_path, next_text)
    update_rc_version(rc_path, next_version)

    output = os.environ.get("GITHUB_OUTPUT")
    if output:
        with open(output, "a", encoding="utf-8") as handle:
            handle.write(f"version={next_text}\n")
            if upstream_version is not None:
                handle.write(f"upstream_version={format_version(upstream_version)}\n")

    print(f"版本基准: {format_version(base)} ({base_source})")
    print(f"下一个版本: {next_text}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
