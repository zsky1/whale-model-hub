#!/usr/bin/env python3
"""版本管理辅助脚本：从 Cargo.toml 读取唯一版本源，供本地与 CI 共用。

用法:
    python scripts/version.py get              # 输出当前版本号，如 1.0.0
    python scripts/version.py check 1.0.0      # 校验给定版本与 Cargo.toml 一致
    python scripts/version.py tag               # 输出 tag 名，如 v1.0.0
    python scripts/version.py notes 1.0.0       # 输出 CHANGELOG 中该版本的说明段落
"""
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def read_version() -> str:
    cargo = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    # 只匹配 [package] 段内的顶层 version 字段
    in_package = False
    for line in cargo.splitlines():
        s = line.strip()
        if s.startswith("["):
            in_package = s == "[package]"
            continue
        if in_package:
            m = re.match(r'^version\s*=\s*"([^"]+)"', s)
            if m:
                return m.group(1)
    raise SystemExit("无法从 Cargo.toml [package] 读取 version")


def valid(version: str) -> bool:
    return bool(re.fullmatch(r"\d+\.\d+\.\d+", version))


def main() -> None:
    v = read_version()
    if not valid(v):
        raise SystemExit(f"版本号格式非法（需 x.y.z）: {v}")
    if len(sys.argv) < 2:
        print(v)
        return
    cmd = sys.argv[1]
    if cmd == "get":
        print(v)
    elif cmd == "tag":
        print("v" + v)
    elif cmd == "check":
        if len(sys.argv) < 3:
            raise SystemExit("用法: version.py check <版本号>")
        want = sys.argv[2].lstrip("v")
        if want != v:
            raise SystemExit(f"版本不一致: 期望 {v}, 得到 {want}")
        print(v)
    elif cmd == "notes":
        if len(sys.argv) < 3:
            raise SystemExit("用法: version.py notes <版本号>")
        target = sys.argv[2].lstrip("v")
        changelog = ROOT / "CHANGELOG.md"
        if not changelog.exists():
            print(f"版本 {target}")
            return
        lines = changelog.read_text(encoding="utf-8").splitlines()
        out, capturing = [], False
        for line in lines:
            if line.startswith("## ["):
                if capturing:
                    break
                if line.startswith(f"## [{target}]") or line.startswith(f"## [{target}] -"):
                    capturing = True
                    continue
            if capturing:
                out.append(line)
        text = "\n".join(out).strip()
        print(text if text else f"版本 {target}，详见 CHANGELOG.md。")
    else:
        raise SystemExit(f"未知命令: {cmd}")


if __name__ == "__main__":
    main()
