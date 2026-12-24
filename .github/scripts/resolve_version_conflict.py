#!/usr/bin/env python3
"""Auto-resolve the expected version-only merge conflict.

Fork release commits bump the version in Cargo.toml / Cargo.lock / src/app.rc.
When upstream also bumps its version, Git conflicts on those lines. Resolution is
only allowed when our side differs from the merge base exclusively in those
version fields; otherwise the caller aborts the merge and opens a manual-conflict
issue.
"""

import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
ALLOWED = {"Cargo.toml", "Cargo.lock", "src/app.rc"}
PACKAGE_NAME = "multi-open-wechat"


def git_show(spec: str) -> bytes | None:
    try:
        return subprocess.check_output(["git", "show", spec], cwd=ROOT, stderr=subprocess.DEVNULL)
    except Exception:
        return None


def normalize_toml(text: str) -> str:
    lines = []
    in_package = False
    seen_version = False
    for raw in text.splitlines():
        line = raw.rstrip("\r")
        stripped = line.strip()
        if stripped.startswith("["):
            in_package = stripped == "[package]"
        elif in_package and not seen_version and re.match(r'^version\s*=\s*".*"$', stripped):
            line = re.sub(r'^(\s*version\s*=\s*")[^"]*(")', r"\1<version>\2", line)
            seen_version = True
        lines.append(line)
    if not seen_version:
        raise ValueError("Cargo.toml 中未找到 package version")
    return "\n".join(lines)


def normalize_lock(text: str) -> str:
    lines = []
    in_package = False
    is_target = False
    seen_version = False
    for raw in text.splitlines():
        line = raw.rstrip("\r")
        stripped = line.strip()
        if stripped == "[[package]]":
            in_package = True
            is_target = False
        elif in_package and stripped.startswith("name = "):
            is_target = stripped == f'name = "{PACKAGE_NAME}"'
        elif in_package and is_target and not seen_version and re.match(r'^version\s*=\s*".*"$', stripped):
            line = re.sub(r'^(\s*version\s*=\s*")[^"]*(")', r"\1<version>\2", line)
            seen_version = True
        lines.append(line)
    if not seen_version:
        raise ValueError(f"Cargo.lock 中未找到 {PACKAGE_NAME} 的 version")
    return "\n".join(lines)


def normalize_rc(text: str) -> str:
    lines = []
    seen: set[str] = set()
    patterns = [
        ("fileversion", r"^(\s*FILEVERSION\s+)\d+,\d+,\d+(?:,\d+)?"),
        ("productversion", r"^(\s*PRODUCTVERSION\s+)\d+,\d+,\d+(?:,\d+)?"),
        ("filevalue", r'^(\s*VALUE\s+"FileVersion"\s*,\s*")[^"]+(")'),
        ("productvalue", r'^(\s*VALUE\s+"ProductVersion"\s*,\s*")[^"]+(")'),
    ]
    for raw in text.splitlines():
        line = raw.rstrip("\r")
        for name, pattern in patterns:
            if re.match(pattern, line):
                if name.endswith("value"):
                    line = re.sub(pattern, r"\1<version>\2", line)
                else:
                    line = re.sub(pattern, r"\1<version>", line)
                seen.add(name)
                break
        lines.append(line)
    if len(seen) != len(patterns):
        raise ValueError("src/app.rc 中缺少版本资源字段")
    return "\n".join(lines)


def normalize(path: str, data: bytes) -> str:
    text = data.decode("utf-8")
    if path == "Cargo.toml":
        return normalize_toml(text)
    if path == "Cargo.lock":
        return normalize_lock(text)
    if path == "src/app.rc":
        return normalize_rc(text)
    raise ValueError(f"不支持自动解决的文件: {path}")


def main() -> int:
    try:
        raw = subprocess.check_output(
            ["git", "diff", "--name-only", "--diff-filter=U"], cwd=ROOT, text=True
        )
    except Exception as exc:
        print(f"无法读取冲突文件列表: {exc}")
        return 1
    conflicted = [line.strip() for line in raw.splitlines() if line.strip()]
    if not conflicted:
        print("没有可自动解决的版本冲突。")
        return 1
    unexpected = [name for name in conflicted if name not in ALLOWED]
    if unexpected:
        print("存在非版本文件冲突：" + ", ".join(unexpected))
        return 1

    resolved: list[str] = []
    for path in conflicted:
        base = git_show(f":1:{path}")
        ours = git_show(f":2:{path}")
        theirs = git_show(f":3:{path}")
        if base is None or ours is None or theirs is None:
            print(f"{path} 不是普通的双边修改冲突，无法自动解决。")
            return 1
        try:
            if normalize(path, base) != normalize(path, ours):
                print(f"{path} 中我方改动不只有版本号，无法自动解决。")
                return 1
        except ValueError as exc:
            print(str(exc))
            return 1
        # 我方只有版本行改动，采用上游文件，随后由 bump_version.py 统一递增版本。
        (ROOT / path).write_bytes(theirs)
        resolved.append(path)

    print("已自动解决版本号冲突：" + ", ".join(resolved))
    return 0


if __name__ == "__main__":
    sys.exit(main())
